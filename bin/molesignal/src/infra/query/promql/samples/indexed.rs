// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Reading a sample file by its series index (see [`SeriesIndex`]): the selector is matched
//! against the labels of each series the file holds, and only the time and value of the rows of
//! the series it selects are decoded. A run of rows is one series, so its samples go to the
//! series' sink together, with nothing to compare from one row to the next.

use std::ops::Range;

use arrow::{
    array::AsArray,
    datatypes::{Float64Type, TimestampMicrosecondType},
};
use parquet::arrow::arrow_reader::{RowSelection, RowSelector};

use super::*;
use crate::infra::storage::series_index::{SeriesColumn, SeriesIndex, SeriesSemantics};

/// Rows one task decodes: a file with more selected rows is cut into pieces between two series,
/// so that a metric of many series is decoded on several threads.
const PIECE_ROWS: u64 = 512 * 1024;

/// Some of the series a selector selects in one file, in file order.
#[derive(Debug, Clone)]
pub(super) struct Piece {
    pub(super) index: Arc<SeriesIndex>,
    pub(super) series: Range<usize>,
    /// The places of the selected series in the index; `series` is the part of it to read.
    pub(super) selected: Arc<[u32]>,
}

impl Piece {
    fn series(&self) -> &[u32] {
        &self.selected[self.series.clone()]
    }

    /// The rows of the piece's series, as the reader wants them.
    fn selection(&self) -> RowSelection {
        let mut selectors: Vec<RowSelector> = Vec::new();
        let mut at = 0;

        for &series in self.series() {
            let rows = self.index.rows(series as usize);
            let count = (rows.end - rows.start) as usize;

            match selectors.last_mut() {
                Some(last) if rows.start == at => last.row_count += count,
                _ => {
                    if rows.start > at {
                        selectors.push(RowSelector::skip((rows.start - at) as usize));
                    }

                    selectors.push(RowSelector::select(count));
                }
            }

            at = rows.end;
        }

        let rest = self.index.file_rows() - at;

        if rest > 0 {
            selectors.push(RowSelector::skip(rest as usize));
        }

        RowSelection::from(selectors)
    }
}

/// The pieces of a file to read for the selector, none when it selects no series of the file.
/// `None` when the index does not say all the query needs, and the file is read by its label
/// columns: a selected series has a meaning of its own on every row, or the index has a label the
/// query does not read (`columns`).
pub(super) fn pieces(
    index: &Arc<SeriesIndex>,
    filter: &MetricFilter,
    matchers: &Matchers,
    columns: Option<&[String]>,
) -> Option<Vec<Piece>> {
    let known = columns.is_none_or(|columns| {
        index
            .label_columns()
            .iter()
            .all(|label| columns.iter().any(|column| column == label.name()))
    });

    if !known {
        return None;
    }

    let selected = selected(index, filter, matchers);

    if selected
        .iter()
        .any(|series| index.semantics(*series as usize) == SeriesSemantics::PerRow)
    {
        return None;
    }

    let selected = Arc::<[u32]>::from(selected);
    let mut pieces = Vec::new();
    let mut start = 0;
    let mut rows = 0;

    for (at, series) in selected.iter().enumerate() {
        let series = index.rows(*series as usize);
        rows += series.end - series.start;

        if rows >= PIECE_ROWS || at + 1 == selected.len() {
            pieces.push(Piece {
                index: index.clone(),
                series: start..at + 1,
                selected: selected.clone(),
            });

            start = at + 1;
            rows = 0;
        }
    }

    Some(pieces)
}

/// The series of `index` the selector selects, in file order: a matcher is asked once about each
/// distinct value of its label, not once per series.
fn selected(index: &SeriesIndex, filter: &MetricFilter, matchers: &Matchers) -> Vec<u32> {
    let plain = matchers
        .matchers
        .iter()
        .map(|matcher| LabelTest::of(index, matcher))
        .collect::<Vec<_>>();

    let or_groups = matchers
        .or_matchers
        .iter()
        .map(|group| {
            group
                .iter()
                .map(|matcher| LabelTest::of(index, matcher))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();

    // As `MatcherColumns::matches` decides for a row.
    let matches = |series: usize| {
        plain.iter().all(|test| test.passes(series))
            && (or_groups.is_empty()
                || !plain.is_empty()
                || or_groups
                    .iter()
                    .any(|group| group.iter().all(|test| test.passes(series))))
    };

    index
        .metrics()
        .filter(|(name, _)| filter.accepts(name))
        .flat_map(|(_, series)| series)
        .filter(|series| matches(*series))
        .map(|series| series as u32)
        .collect()
}

/// What a matcher says of each value of its label.
enum LabelTest<'a> {
    /// The same for every series: the metric name, matched already, or a label no series has.
    Always(bool),
    /// By the place of the value; the last is for a series without the label.
    ByValue(&'a SeriesColumn, Vec<bool>),
}

impl<'a> LabelTest<'a> {
    fn of(index: &'a SeriesIndex, matcher: &Matcher) -> Self {
        if matcher.name == "__name__" {
            return Self::Always(true);
        }

        let column = index
            .label_columns()
            .iter()
            .find(|column| column.name() == matcher.name);

        match column {
            Some(column) => Self::ByValue(
                column,
                column
                    .values()
                    .iter()
                    .map(String::as_str)
                    .chain([""])
                    .map(|value| matcher_matches_value(matcher, value))
                    .collect(),
            ),
            None => Self::Always(matcher_matches_value(matcher, "")),
        }
    }

    fn passes(&self, series: usize) -> bool {
        match self {
            Self::Always(passes) => *passes,
            Self::ByValue(column, passes) => passes[column.id(series)],
        }
    }
}

impl FileRead {
    /// Decodes the times and values of the piece's rows and gives each series its samples.
    /// Returns the rows read.
    pub(super) async fn read_piece<S: SeriesSink>(
        &self,
        object_key: &str,
        size_bytes: u64,
        piece: &Piece,
        builder: &mut SeriesBuilder<'_, S>,
    ) -> Result<u64> {
        let mut batches = self
            .reader
            .stream_rows_from_store(
                self.store.clone(),
                object_key,
                size_bytes,
                &["_timestamp", "value"],
                piece.selection(),
            )
            .await?;

        let mut runs = piece.series().iter().map(|&series| {
            let rows = piece.index.rows(series as usize);
            (series as usize, (rows.end - rows.start) as usize)
        });

        let mut run = runs.next();
        let mut read = 0;

        while let Some(batch) = batches.next().await {
            let batch = batch?;
            let (Some(times), Some(values)) = (
                batch.column_by_name("_timestamp"),
                batch.column_by_name("value"),
            ) else {
                // A file of rows that carry no value, such as exemplars alone.
                break;
            };

            // Whole numbers may be stored as integers.
            let values = arrow::compute::cast(values, &DataType::Float64)
                .map_err(|error| Error::internal(format!("sample values: {error}")))?;
            let values = values.as_primitive::<Float64Type>();
            let times = times
                .as_primitive_opt::<TimestampMicrosecondType>()
                .ok_or_else(|| Error::internal("sample times are not microseconds"))?;

            let mut at = 0;
            read += batch.num_rows() as u64;

            while at < batch.num_rows()
                && let Some((series, left)) = &mut run
            {
                let rows = (*left).min(batch.num_rows() - at);
                builder.push_run(&piece.index, *series, times, values, at..at + rows)?;

                at += rows;
                *left -= rows;

                if *left == 0 {
                    run = runs.next();
                }
            }
        }

        Ok(read)
    }
}

#[cfg(test)]
mod tests;
