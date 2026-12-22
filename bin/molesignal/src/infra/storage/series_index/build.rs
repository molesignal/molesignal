// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Gathering a segment's series index from its rows as they are written. The rows come in the
//! storage order, so a series is a run of rows with the same metric name and labels, newest first.

use std::{collections::HashMap, ops::Range};

use arrow::{
    array::{Array, ArrayRef, AsArray, BooleanArray, RecordBatch, StringArray},
    compute::{cast, partition},
    datatypes::{DataType, TimestampMicrosecondType},
};
use domain::{
    metrics::{METRIC_MONOTONIC_FIELD, METRIC_TEMPORALITY_FIELD},
    storage::DatasetTypeId,
};

use super::{SeriesColumn, SeriesIndex, SeriesSemantics, Stored, times::SeriesTimesBuilder};
use crate::infra::storage::{
    arrow_schema::TS_COL,
    parquet::partition::{is_metric_dataset, metric_series_columns},
};

/// The fewest rows a series has on average for the segment to get an index. A flush of a few
/// seconds holds a row or two of each series: its index would be as large as the file and cost
/// one more object to write, for a file that compaction soon replaces.
const MIN_ROWS_PER_SERIES: u64 = 4;

pub struct SeriesIndexBuilder {
    /// The metric name, then the labels by name.
    columns: Vec<ColumnBuilder>,
    rows: Vec<u32>,
    semantics: Vec<SeriesSemantics>,
    times: SeriesTimesBuilder,
    file_rows: u64,
    /// The time of the row before.
    last_time: i64,
    /// A row could not be placed in a run, or a run is not in time order: the segment gets no
    /// index.
    given_up: bool,
}

/// One column's values as they are met.
struct ColumnBuilder {
    name: String,
    values: Vec<String>,
    known: HashMap<String, u32>,
    ids: Vec<Option<u32>>,
}

impl ColumnBuilder {
    fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            values: Vec::new(),
            known: HashMap::new(),
            ids: Vec::new(),
        }
    }

    /// Whether the series added last has `value`.
    fn repeats(&self, value: Option<&str>) -> bool {
        self.ids
            .last()
            .is_some_and(|last| last.map(|id| self.values[id as usize].as_str()) == value)
    }

    fn push(&mut self, value: Option<&str>) {
        // Neighbouring series share most of their labels.
        if self.repeats(value) {
            self.ids.extend_from_within(self.ids.len() - 1..);
            return;
        }

        let id = value.map(|value| match self.known.get(value) {
            Some(id) => *id,
            None => {
                let id = self.values.len() as u32;
                self.values.push(value.to_owned());
                self.known.insert(value.to_owned(), id);
                id
            }
        });

        self.ids.push(id);
    }

    fn finish(self) -> SeriesColumn {
        let none = self.values.len() as u32;

        SeriesColumn {
            name: self.name,
            ids: self.ids.iter().map(|id| id.unwrap_or(none)).collect(),
            values: self.values,
        }
    }
}

impl SeriesIndexBuilder {
    /// `None` when `dataset_type` does not keep the rows of a series together.
    pub fn new(dataset_type: &DatasetTypeId) -> Option<Self> {
        is_metric_dataset(dataset_type).then(|| Self {
            columns: Vec::new(),
            rows: Vec::new(),
            semantics: Vec::new(),
            times: SeriesTimesBuilder::default(),
            file_rows: 0,
            last_time: i64::MAX,
            given_up: false,
        })
    }

    /// Adds the rows of `batch`, which follow the rows added before in the file. Every batch of a
    /// file has the same columns.
    pub fn add(&mut self, batch: &RecordBatch) {
        if self.given_up || batch.num_rows() == 0 {
            return;
        }

        if self.runs(batch).is_none() {
            self.given_up = true;
            self.columns.clear();
        }
    }

    /// The index, unless it was given up or would not be worth reading.
    pub fn finish(self) -> Option<SeriesIndex> {
        let series = self.rows.len() as u64;

        if self.given_up || series == 0 || self.file_rows < series * MIN_ROWS_PER_SERIES {
            return None;
        }

        let mut columns = self.columns.into_iter().map(ColumnBuilder::finish);

        Some(SeriesIndex::new(Stored {
            metric: columns.next()?,
            labels: columns.collect(),
            rows: self.rows,
            semantics: self.semantics,
            times: self.times.finish(),
        }))
    }

    /// Splits the batch into runs and adds each; `None` when it cannot.
    fn runs(&mut self, batch: &RecordBatch) -> Option<()> {
        let schema = batch.schema();
        let names = metric_series_columns(schema.as_ref());

        if self.columns.is_empty() {
            self.columns = names.iter().map(|name| ColumnBuilder::new(name)).collect();
        }

        if !self.columns.iter().map(|column| &column.name).eq(&names) {
            return None;
        }

        let texts = names
            .iter()
            .map(|name| cast(batch.column_by_name(name)?, &DataType::Utf8).ok())
            .collect::<Option<Vec<ArrayRef>>>()?;

        let times = batch
            .column_by_name(TS_COL)?
            .as_primitive_opt::<TimestampMicrosecondType>()
            .filter(|times| times.null_count() == 0)?;

        let meaning = Meaning::of(batch)?;
        let mut told_apart = texts.clone();
        told_apart.extend(meaning.columns());

        let ranges = partition(&told_apart).ok()?.ranges();
        let texts = texts
            .iter()
            .map(|text| text.as_string::<i32>())
            .collect::<Vec<_>>();

        for range in ranges {
            let semantics = meaning.at(range.start);
            self.run(&texts, times.values(), range, semantics)?;
        }

        Some(())
    }

    /// Adds a run of rows with the same labels and the same meaning: a new series, or more rows
    /// of the last one.
    fn run(
        &mut self,
        texts: &[&StringArray],
        times: &[i64],
        range: Range<usize>,
        semantics: SeriesSemantics,
    ) -> Option<()> {
        let rows = u32::try_from(range.len()).ok()?;
        let value = |text: &StringArray| text.is_valid(range.start).then_some(range.start);

        let continues = self
            .columns
            .iter()
            .zip(texts)
            .all(|(column, text)| column.repeats(value(text).map(|row| text.value(row))));

        if continues {
            let last = self.rows.last_mut()?;
            *last = last.checked_add(rows)?;

            let known = self.semantics.last_mut()?;

            if *known != semantics {
                *known = SeriesSemantics::PerRow;
            }
        } else {
            for (column, text) in self.columns.iter_mut().zip(texts) {
                column.push(value(text).map(|row| text.value(row)));
            }

            self.rows.push(rows);
            self.semantics.push(semantics);
            self.times.close();
            self.last_time = i64::MAX;
        }

        let times = &times[range];

        if times[0] > self.last_time || !times.is_sorted_by(|newer, older| newer >= older) {
            return None;
        }

        self.times.add(times);
        self.last_time = times[times.len() - 1];
        self.file_rows += u64::from(rows);
        Some(())
    }
}

/// The columns that say what a row's sample means to `rate`; a file without them says nothing.
struct Meaning {
    temporality: Option<ArrayRef>,
    monotonic: Option<BooleanArray>,
}

impl Meaning {
    /// `None` when a column is not of the type intake writes.
    fn of(batch: &RecordBatch) -> Option<Self> {
        let temporality = match batch.column_by_name(METRIC_TEMPORALITY_FIELD) {
            Some(column) => Some(cast(column, &DataType::Utf8).ok()?),
            None => None,
        };

        let monotonic = match batch.column_by_name(METRIC_MONOTONIC_FIELD) {
            Some(column) => Some(column.as_boolean_opt()?.clone()),
            None => None,
        };

        Some(Self {
            temporality,
            monotonic,
        })
    }

    fn columns(&self) -> impl Iterator<Item = ArrayRef> {
        let monotonic = self
            .monotonic
            .clone()
            .map(|column| std::sync::Arc::new(column) as ArrayRef);

        self.temporality.clone().into_iter().chain(monotonic)
    }

    fn at(&self, row: usize) -> SeriesSemantics {
        let delta = self.temporality.as_ref().is_some_and(|column| {
            let column = column.as_string::<i32>();
            column.is_valid(row) && column.value(row) == "delta"
        });

        let up_down = self
            .monotonic
            .as_ref()
            .is_some_and(|column| column.is_valid(row) && !column.value(row));

        match (delta, up_down) {
            (true, _) => SeriesSemantics::PerRow,
            (false, true) => SeriesSemantics::UpDown,
            (false, false) => SeriesSemantics::Counter,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::{
        array::{Float64Array, TimestampMicrosecondArray},
        datatypes::{Field, Schema},
    };
    use domain::storage::type_id::builtin;

    use super::*;
    use crate::infra::storage::parquet::partition::sort_for_storage;

    type Row<'a> = (i64, &'a str, Option<&'a str>, Option<&'a str>, Option<bool>);

    fn samples() -> DatasetTypeId {
        DatasetTypeId::builtin(builtin::DATASET_METRIC_SAMPLES)
    }

    fn batch(rows: &[Row<'_>]) -> RecordBatch {
        let times = TimestampMicrosecondArray::from_iter_values(rows.iter().map(|row| row.0));
        let names = StringArray::from_iter_values(rows.iter().map(|row| row.1));
        let hosts = rows.iter().map(|row| row.2).collect::<StringArray>();
        let temporality = rows.iter().map(|row| row.3).collect::<StringArray>();
        let monotonic = rows.iter().map(|row| row.4).collect::<BooleanArray>();
        let values = Float64Array::from(vec![1.0; rows.len()]);

        let schema = Schema::new(vec![
            Field::new(TS_COL, times.data_type().clone(), false),
            Field::new("metric_name", DataType::Utf8, false),
            Field::new("host", DataType::Utf8, true),
            Field::new(METRIC_TEMPORALITY_FIELD, DataType::Utf8, true),
            Field::new(METRIC_MONOTONIC_FIELD, DataType::Boolean, true),
            Field::new("value", DataType::Float64, true),
        ]);

        RecordBatch::try_new(
            Arc::new(schema),
            vec![
                Arc::new(times),
                Arc::new(names),
                Arc::new(hosts),
                Arc::new(temporality),
                Arc::new(monotonic),
                Arc::new(values),
            ],
        )
        .unwrap()
    }

    fn sorted(rows: &[Row<'_>]) -> RecordBatch {
        sort_for_storage(batch(rows), &samples()).unwrap()
    }

    /// Five rows of each series, however the file is cut into batches.
    #[test]
    fn each_run_of_rows_is_a_series_across_batches() {
        let rows = (0..5)
            .flat_map(|time| {
                [
                    (time, "up", Some("a"), None, None),
                    (time, "up", None, None, Some(false)),
                    (time, "load", Some("b"), Some("delta"), None),
                    (time, "load", Some("a"), None, Some(true)),
                ]
            })
            .collect::<Vec<Row<'_>>>();

        let batch = sorted(&rows);

        for step in [1, 3, 7, 20] {
            let mut builder = SeriesIndexBuilder::new(&samples()).unwrap();

            for start in (0..batch.num_rows()).step_by(step) {
                builder.add(&batch.slice(start, step.min(batch.num_rows() - start)));
            }

            let index = builder.finish().expect("an index");

            let series = (0..index.len())
                .map(|series| {
                    (
                        index.metric().value(series).unwrap(),
                        index.labels(series).next().map(|(_, value)| value),
                        index.rows(series),
                        index.semantics(series),
                    )
                })
                .collect::<Vec<_>>();

            assert_eq!(
                series,
                [
                    ("up", Some("a"), 0..5, SeriesSemantics::Counter),
                    ("up", None, 5..10, SeriesSemantics::UpDown),
                    ("load", Some("b"), 10..15, SeriesSemantics::PerRow),
                    ("load", Some("a"), 15..20, SeriesSemantics::Counter),
                ],
                "batches of {step}"
            );
            assert!(
                (0..index.len()).all(|series| index.times(series).is_none()),
                "four series are too few to keep their times"
            );
        }
    }

    /// Samples taken together have one list of times, wherever the batches are cut.
    #[test]
    fn the_times_series_share_are_kept_once() {
        let hosts = (0..16).map(|host| format!("h{host}")).collect::<Vec<_>>();

        let rows = (0..6)
            .flat_map(|time| {
                hosts
                    .iter()
                    .map(move |host| (time * 15, "up", Some(host.as_str()), None, None))
            })
            .collect::<Vec<Row<'_>>>();

        let batch = sorted(&rows);

        for step in [1, 5, 96] {
            let mut builder = SeriesIndexBuilder::new(&samples()).unwrap();

            for start in (0..batch.num_rows()).step_by(step) {
                builder.add(&batch.slice(start, step.min(batch.num_rows() - start)));
            }

            let index = builder.finish().unwrap();
            let index = SeriesIndex::decode(&index.encode().unwrap()).unwrap();

            assert_eq!(index.times(7), Some([75, 60, 45, 30, 15, 0].as_slice()));
            assert_eq!(index.rows_within(15, 45).unwrap().of(7), 2..4);
        }
    }

    #[test]
    fn a_series_whose_rows_differ_in_meaning_is_told_row_by_row() {
        let rows = (0..8)
            .map(|time| (time, "up", Some("a"), None, Some(time % 2 == 0)))
            .collect::<Vec<Row<'_>>>();

        let mut builder = SeriesIndexBuilder::new(&samples()).unwrap();
        builder.add(&sorted(&rows));
        let index = builder.finish().unwrap();

        assert_eq!((index.len(), index.rows(0)), (1, 0..8));
        assert_eq!(index.semantics(0), SeriesSemantics::PerRow);
    }

    #[test]
    fn short_series_unsorted_rows_and_other_datasets_get_no_index() {
        let short = (0..12)
            .map(|time| {
                (
                    time,
                    "up",
                    Some(if time < 6 { "a" } else { "b" }),
                    None,
                    None,
                )
            })
            .chain((0..10).map(|time| {
                (
                    time,
                    ["c", "d", "e", "f", "g"][time as usize % 5],
                    None,
                    None,
                    None,
                )
            }))
            .collect::<Vec<Row<'_>>>();

        let mut builder = SeriesIndexBuilder::new(&samples()).unwrap();
        builder.add(&sorted(&short));
        assert!(builder.finish().is_none());

        let ascending = (0..8)
            .map(|time| (time, "up", None, None, None))
            .collect::<Vec<Row<'_>>>();

        let mut builder = SeriesIndexBuilder::new(&samples()).unwrap();
        builder.add(&batch(&ascending));
        assert!(builder.finish().is_none());

        let logs = DatasetTypeId::builtin(builtin::DATASET_LOG_RECORDS);
        assert!(SeriesIndexBuilder::new(&logs).is_none());
    }
}
