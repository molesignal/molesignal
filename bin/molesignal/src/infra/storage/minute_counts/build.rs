// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Gathering a segment's minute counts from its rows as they are written. The rows of a clustered
//! segment come by time slice and then by the clustering fields, so neighbouring rows mostly share
//! their minute and values and are tallied a run at a time. Spans come by time alone: nearly every
//! row changes a value, so a value and a combination of values are known by small numbers and no
//! row copies its text.

use arrow::{
    array::{
        Array, ArrayRef, AsArray, Int64Array, RecordBatch, StringArray, TimestampMicrosecondArray,
    },
    compute::cast,
    datatypes::DataType,
};
use domain::{
    storage::{DatasetTypeId, type_id::builtin},
    stream::{Clustering, FieldType, StreamDefinition},
};
use hashbrown::HashMap;

use super::{MAX_ENTRIES, MINUTE, MinuteCounts, Sums};

/// The time column every row has.
const TIMESTAMP_COLUMN: &str = "_timestamp";
/// What spans are counted by: a service's requests and its errors are what is asked of them most.
const SPAN_FIELDS: [&str; 2] = ["service.name", "status_code"];
/// What is added up over spans.
const SPAN_DURATION: &str = "duration_ns";
/// The number of a row without a value. Values are numbered from 1.
const NO_VALUE: u32 = 0;
/// The combination of no values at all, which every other one starts from.
const EMPTY: u32 = 0;

/// Rows of one minute and one combination of values.
#[derive(Default)]
struct Tally {
    rows: u64,
    total: i64,
}

/// Neighbouring rows that share their minute and values.
struct Run {
    minute: i64,
    combination: u32,
    tally: Tally,
}

pub struct MinuteCountsBuilder {
    fields: Vec<String>,
    /// The number field added up, until a row lacks it or a sum does not fit.
    summed: Option<String>,
    /// Each field's values met so far with their numbers.
    values: Vec<HashMap<String, u32>>,
    /// The number of a combination: of the one of the fields before, and the next field's value.
    combinations: HashMap<(u32, u32), u32>,
    /// What each combination was made of, by its number.
    parts: Vec<(u32, u32)>,
    tallies: HashMap<(i64, u32), Tally>,
    /// The rows could not all be counted, or took too many combinations: the segment gets no
    /// counts.
    given_up: bool,
}

impl MinuteCountsBuilder {
    /// Counts by the fields of `clustering`, or for spans written without one by service and
    /// status. `None` when there is nothing to count by, or when a clustering field is encrypted:
    /// its values are ciphertext, different in every row.
    pub fn new(
        stream: &StreamDefinition,
        dataset_type: &DatasetTypeId,
        clustering: Option<&Clustering>,
    ) -> Option<Self> {
        let plain = |name: &str, data_type: Option<FieldType>| {
            stream.schema.fields.iter().any(|field| {
                field.name == name
                    && !field.encrypted
                    && data_type.is_none_or(|data_type| field.data_type == data_type)
            })
        };

        if let Some(clustering) = clustering.filter(|clustering| !clustering.is_empty()) {
            let encrypted = stream
                .schema
                .fields
                .iter()
                .any(|field| field.encrypted && clustering.fields.contains(&field.name));

            return (!encrypted).then(|| Self::by(clustering.fields.clone(), None));
        }

        let spans = *dataset_type == DatasetTypeId::builtin(builtin::DATASET_TRACE_SPANS)
            && SPAN_FIELDS
                .iter()
                .all(|field| plain(field, Some(FieldType::Utf8)));

        spans.then(|| {
            Self::by(
                SPAN_FIELDS.map(str::to_owned).to_vec(),
                plain(SPAN_DURATION, Some(FieldType::Int64)).then(|| SPAN_DURATION.to_owned()),
            )
        })
    }

    fn by(fields: Vec<String>, summed: Option<String>) -> Self {
        Self {
            values: vec![HashMap::new(); fields.len()],
            fields,
            summed,
            combinations: HashMap::new(),
            parts: vec![(EMPTY, NO_VALUE)],
            tallies: HashMap::new(),
            given_up: false,
        }
    }

    /// Counts the rows of `batch`. A field the batch lacks has no value in its rows.
    pub fn add(&mut self, batch: &RecordBatch) {
        if self.given_up || batch.num_rows() == 0 {
            return;
        }

        let times = batch
            .column_by_name(TIMESTAMP_COLUMN)
            .and_then(|times| times.as_any().downcast_ref::<TimestampMicrosecondArray>());

        let columns = self
            .fields
            .iter()
            .map(|field| match batch.column_by_name(field) {
                Some(column) => cast(column, &DataType::Utf8).ok().map(Some),
                None => Some(None),
            })
            .collect::<Option<Vec<Option<ArrayRef>>>>();

        let (Some(times), Some(columns)) = (times, columns) else {
            self.give_up();
            return;
        };

        let texts = columns
            .iter()
            .map(|column| column.as_ref().map(|column| column.as_string::<i32>()))
            .collect::<Vec<_>>();

        let numbers = self
            .summed
            .as_ref()
            .and_then(|field| batch.column_by_name(field))
            .and_then(|numbers| numbers.as_any().downcast_ref::<Int64Array>())
            .filter(|numbers| numbers.null_count() == 0);

        if numbers.is_none() {
            self.summed = None;
        }

        self.count(times, &texts, numbers);
    }

    /// The counts, unless they were given up.
    pub fn finish(self) -> Option<MinuteCounts> {
        if self.given_up || self.tallies.is_empty() {
            return None;
        }

        // Each field's values sorted, and the place there of each value's number. A row without a
        // value is named by the number of values.
        let (values, places): (Vec<Vec<String>>, Vec<Vec<u32>>) = self
            .values
            .into_iter()
            .map(|numbered| {
                let mut sorted = numbered.into_iter().collect::<Vec<_>>();
                sorted.sort_unstable();

                let mut places = vec![sorted.len() as u32; sorted.len() + 1];

                for (place, (_, number)) in sorted.iter().enumerate() {
                    places[*number as usize] = place as u32;
                }

                let sorted = sorted.into_iter().map(|(value, _)| value).collect();
                (sorted, places)
            })
            .unzip();

        let mut entries = self
            .tallies
            .into_iter()
            .map(|((minute, combination), tally)| {
                let mut ids = vec![0; places.len()];
                let mut combination = combination;

                for (field, id) in ids.iter_mut().enumerate().rev() {
                    let (before, value) = self.parts[combination as usize];
                    *id = places[field][value as usize];
                    combination = before;
                }

                (minute, ids, tally)
            })
            .collect::<Vec<_>>();

        entries.sort_unstable_by(|left, right| (left.0, &left.1).cmp(&(right.0, &right.1)));

        let ids = (0..places.len())
            .map(|field| entries.iter().map(|(_, ids, _)| ids[field]).collect())
            .collect();

        let sums = self.summed.map(|field| Sums {
            field,
            totals: entries.iter().map(|(_, _, tally)| tally.total).collect(),
        });

        Some(MinuteCounts {
            minutes: entries.iter().map(|(minute, _, _)| *minute).collect(),
            rows: entries.iter().map(|(_, _, tally)| tally.rows).collect(),
            fields: self.fields,
            values,
            ids,
            sums,
        })
    }

    fn count(
        &mut self,
        times: &TimestampMicrosecondArray,
        texts: &[Option<&StringArray>],
        numbers: Option<&Int64Array>,
    ) {
        let mut run: Option<Run> = None;
        // The value of each field in the row before, and its number.
        let mut last: Vec<(Option<&str>, u32)> = vec![(None, NO_VALUE); texts.len()];

        for row in 0..times.len() {
            let minute = times.value(row).div_euclid(MINUTE);
            let mut changed = false;

            for (field, text) in texts.iter().enumerate() {
                let value = text_value(*text, row);

                if value != last[field].0 {
                    last[field] = (value, self.number(field, value));
                    changed = true;
                }
            }

            let number = numbers.map_or(0, |numbers| numbers.value(row));

            if let Some(run) = &mut run
                && !changed
                && run.minute == minute
            {
                run.tally.rows += 1;

                match run.tally.total.checked_add(number) {
                    Some(total) => run.tally.total = total,
                    // The sum does not fit: nothing is added up for this segment.
                    None => self.summed = None,
                }

                continue;
            }

            if let Some(done) = run.take() {
                self.tally(done);

                // Nothing is left to number the values of the other rows by.
                if self.given_up {
                    return;
                }
            }

            run = Some(Run {
                minute,
                combination: self.combination(&last),
                tally: Tally {
                    rows: 1,
                    total: number,
                },
            });
        }

        if let Some(done) = run {
            self.tally(done);
        }
    }

    /// The number of `value` of the field at `field`, a new one the first time it is met.
    fn number(&mut self, field: usize, value: Option<&str>) -> u32 {
        let Some(value) = value else {
            return NO_VALUE;
        };

        let known = &mut self.values[field];

        if let Some(number) = known.get(value) {
            return *number;
        }

        let number = known.len() as u32 + 1;
        known.insert(value.to_owned(), number);
        number
    }

    /// The number of the combination of the fields' `values`, a new one the first time it is met.
    fn combination(&mut self, values: &[(Option<&str>, u32)]) -> u32 {
        values.iter().fold(EMPTY, |before, (_, value)| {
            let part = (before, *value);

            *self.combinations.entry(part).or_insert_with(|| {
                self.parts.push(part);
                self.parts.len() as u32 - 1
            })
        })
    }

    fn tally(&mut self, run: Run) {
        if self.given_up {
            return;
        }

        let into = self
            .tallies
            .entry((run.minute, run.combination))
            .or_default();

        into.rows += run.tally.rows;

        match into.total.checked_add(run.tally.total) {
            Some(total) => into.total = total,
            None => self.summed = None,
        }

        if self.tallies.len() > MAX_ENTRIES {
            self.give_up();
        }
    }

    fn give_up(&mut self) {
        *self = Self {
            given_up: true,
            ..Self::by(Vec::new(), None)
        };
    }
}

/// The value of `row` in a field's text, `None` where the field has none.
fn text_value(text: Option<&StringArray>, row: usize) -> Option<&str> {
    text.filter(|text| text.is_valid(row))
        .map(|text| text.value(row))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::{
        array::BooleanArray,
        datatypes::{Field, Schema as ArrowSchema, TimeUnit},
    };
    use domain::stream::{FieldDef, Schema, StreamIndexType, StreamType};
    use kernel::{ids::Id, time::TimestampMicros};

    use super::*;

    fn stream(encrypted: bool) -> StreamDefinition {
        let field = |name: &str, data_type| FieldDef {
            name: name.into(),
            data_type,
            nullable: true,
            index_type: StreamIndexType::None,
            encrypted: encrypted && name == "service",
        };

        StreamDefinition {
            id: Id::new(),
            org_id: Id::from_string("org"),
            name: "logs".into(),
            stream_type: StreamType::LOGS,
            schema: Schema {
                fields: vec![
                    field("service", FieldType::Utf8),
                    field("status", FieldType::Int64),
                ],
            },
            retention: None,
            created_at: TimestampMicros(0),
            updated_at: TimestampMicros(0),
        }
    }

    fn logs() -> DatasetTypeId {
        DatasetTypeId::builtin(builtin::DATASET_LOG_RECORDS)
    }

    fn clustering(fields: &[&str]) -> Clustering {
        Clustering::new(fields.iter().map(|field| (*field).into()).collect(), MINUTE)
    }

    /// Rows of `(time, service, status)`.
    fn batch(rows: &[(i64, Option<&str>, Option<i64>)]) -> RecordBatch {
        let schema = ArrowSchema::new(vec![
            Field::new(
                TIMESTAMP_COLUMN,
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
            Field::new("service", DataType::Utf8, true),
            Field::new("status", DataType::Int64, true),
            Field::new("ok", DataType::Boolean, true),
        ]);

        let columns: Vec<ArrayRef> = vec![
            Arc::new(
                TimestampMicrosecondArray::from(
                    rows.iter().map(|(time, _, _)| *time).collect::<Vec<_>>(),
                )
                .with_timezone("UTC"),
            ),
            Arc::new(StringArray::from(
                rows.iter()
                    .map(|(_, service, _)| *service)
                    .collect::<Vec<_>>(),
            )),
            Arc::new(Int64Array::from(
                rows.iter()
                    .map(|(_, _, status)| *status)
                    .collect::<Vec<_>>(),
            )),
            Arc::new(BooleanArray::from(vec![true; rows.len()])),
        ];

        RecordBatch::try_new(Arc::new(schema), columns).unwrap()
    }

    /// `(minute, values, rows)` of every entry.
    fn entries(counts: &MinuteCounts) -> Vec<(i64, Vec<Option<String>>, u64)> {
        counts
            .entries(i64::MIN..=i64::MAX, &[])
            .map(|entry| {
                let values = (0..counts.fields().len())
                    .map(|field| counts.value(field, entry).map(str::to_owned))
                    .collect();

                (counts.minute(entry), values, counts.rows(entry))
            })
            .collect()
    }

    fn values(values: &[Option<&str>]) -> Vec<Option<String>> {
        values
            .iter()
            .map(|value| value.map(str::to_owned))
            .collect()
    }

    #[test]
    fn rows_are_counted_by_minute_and_values_across_batches() {
        let mut builder = MinuteCountsBuilder::new(
            &stream(false),
            &logs(),
            Some(&clustering(&["service", "status"])),
        )
        .unwrap();

        builder.add(&batch(&[
            (MINUTE + 1, Some("api"), Some(200)),
            (MINUTE + 2, Some("api"), Some(200)),
            (MINUTE + 3, Some("web"), None),
            (2 * MINUTE, Some("api"), Some(200)),
        ]));

        builder.add(&batch(&[
            (MINUTE + 9, Some("api"), Some(200)),
            (-1, None, Some(500)),
        ]));

        let counts = builder.finish().unwrap();

        assert_eq!(
            entries(&counts),
            vec![
                (-1, values(&[None, Some("500")]), 1),
                (1, values(&[Some("api"), Some("200")]), 3),
                (1, values(&[Some("web"), None]), 1),
                (2, values(&[Some("api"), Some("200")]), 1),
            ]
        );
    }

    #[test]
    fn a_field_the_rows_lack_has_no_value_and_any_type_is_counted_as_text() {
        let mut builder =
            MinuteCountsBuilder::new(&stream(false), &logs(), Some(&clustering(&["ok", "host"])))
                .unwrap();

        builder.add(&batch(&[(0, Some("api"), None), (5, Some("web"), None)]));

        assert_eq!(
            entries(&builder.finish().unwrap()),
            vec![(0, values(&[Some("true"), None]), 2)]
        );
    }

    #[test]
    fn no_counts_without_clustering_or_with_an_encrypted_field() {
        let stream = stream(true);

        assert!(MinuteCountsBuilder::new(&stream, &logs(), None).is_none());
        assert!(MinuteCountsBuilder::new(&stream, &logs(), Some(&Clustering::default())).is_none());
        assert!(
            MinuteCountsBuilder::new(&stream, &logs(), Some(&clustering(&["service"]))).is_none()
        );
        assert!(
            MinuteCountsBuilder::new(&stream, &logs(), Some(&clustering(&["status"]))).is_some()
        );
    }

    #[test]
    fn too_many_combinations_leave_no_counts() {
        let mut builder =
            MinuteCountsBuilder::new(&stream(false), &logs(), Some(&clustering(&["status"])))
                .unwrap();

        // The rows go on with new values after the limit, in the same batch and in the next one.
        let rows = (0..=MAX_ENTRIES as i64 + 10)
            .map(|row| (0, None, Some(row)))
            .collect::<Vec<_>>();

        builder.add(&batch(&rows));
        builder.add(&batch(&rows[..10]));

        assert!(builder.finish().is_none());
    }

    #[test]
    fn a_segment_without_rows_has_no_counts() {
        let builder =
            MinuteCountsBuilder::new(&stream(false), &logs(), Some(&clustering(&["status"])))
                .unwrap();

        assert!(builder.finish().is_none());
    }

    fn spans() -> StreamDefinition {
        let mut stream = stream(false);
        stream.stream_type = StreamType::TRACES;
        stream.schema.fields[0].name = "service.name".into();
        stream.schema.fields[1].name = "status_code".into();
        stream.schema.fields[1].data_type = FieldType::Utf8;

        stream.schema.fields.push(FieldDef {
            name: SPAN_DURATION.into(),
            data_type: FieldType::Int64,
            nullable: true,
            index_type: StreamIndexType::None,
            encrypted: false,
        });

        stream
    }

    /// Spans of `(time, service, status, duration)`.
    fn span_batch(rows: &[(i64, &str, &str, Option<i64>)]) -> RecordBatch {
        let schema = ArrowSchema::new(vec![
            Field::new(
                TIMESTAMP_COLUMN,
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
            Field::new("service.name", DataType::Utf8, true),
            Field::new("status_code", DataType::Utf8, true),
            Field::new(SPAN_DURATION, DataType::Int64, true),
        ]);

        let columns: Vec<ArrayRef> = vec![
            Arc::new(
                TimestampMicrosecondArray::from_iter_values(rows.iter().map(|row| row.0))
                    .with_timezone("UTC"),
            ),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|row| row.1))),
            Arc::new(StringArray::from_iter_values(rows.iter().map(|row| row.2))),
            Arc::new(rows.iter().map(|row| row.3).collect::<Int64Array>()),
        ];

        RecordBatch::try_new(Arc::new(schema), columns).unwrap()
    }

    fn span_counts(batches: &[RecordBatch]) -> MinuteCounts {
        let dataset = DatasetTypeId::builtin(builtin::DATASET_TRACE_SPANS);
        let mut builder = MinuteCountsBuilder::new(&spans(), &dataset, None).unwrap();

        for batch in batches {
            builder.add(batch);
        }

        builder.finish().unwrap()
    }

    #[test]
    fn spans_are_counted_by_service_and_status_with_their_durations() {
        let counts = span_counts(&[
            span_batch(&[
                (0, "web", "OK", Some(5)),
                (1, "api", "OK", Some(7)),
                (2, "web", "OK", Some(11)),
                (3, "web", "ERROR", Some(13)),
            ]),
            span_batch(&[(4, "web", "OK", Some(17)), (MINUTE, "web", "OK", Some(19))]),
        ]);

        assert_eq!(
            entries(&counts),
            vec![
                (0, values(&[Some("api"), Some("OK")]), 1),
                (0, values(&[Some("web"), Some("ERROR")]), 1),
                (0, values(&[Some("web"), Some("OK")]), 3),
                (1, values(&[Some("web"), Some("OK")]), 1),
            ]
        );
        assert_eq!(counts.sums(SPAN_DURATION), Some([7, 13, 33, 19].as_slice()));
    }

    #[test]
    fn durations_are_added_up_only_when_every_span_has_one_and_the_sum_fits() {
        let missing = span_counts(&[
            span_batch(&[(0, "web", "OK", Some(5))]),
            span_batch(&[(1, "web", "OK", None)]),
        ]);
        assert_eq!(missing.sums(SPAN_DURATION), None);
        assert_eq!(missing.total(), 2);

        let huge = [(0, "web", "OK", Some(i64::MAX)), (1, "web", "OK", Some(1))];
        let overflow = span_counts(&[span_batch(&huge)]);
        assert_eq!(overflow.sums(SPAN_DURATION), None);
        assert_eq!(overflow.total(), 2);
    }

    #[test]
    fn only_a_span_dataset_with_both_fields_is_counted_without_clustering() {
        let summary = DatasetTypeId::builtin(builtin::DATASET_TRACE_SUMMARY);
        let dataset = DatasetTypeId::builtin(builtin::DATASET_TRACE_SPANS);

        assert!(MinuteCountsBuilder::new(&spans(), &summary, None).is_none());
        assert!(MinuteCountsBuilder::new(&stream(false), &dataset, None).is_none());
    }
}
