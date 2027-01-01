// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Reading a sample file by its series index (see [`SeriesIndex`]): the selector is matched
//! against the labels of each series the file holds, and only the rows of the series it selects are
//! decoded: of those, only the values of the rows in the query's window when the index has their
//! times, and otherwise the time and value of each. A run of rows is one series, so its samples go
//! to the series' sink together, with nothing to compare from one row to the next.

use std::ops::Range;

use arrow::{
    array::AsArray,
    datatypes::{Float64Type, TimestampMicrosecondType},
};
use parquet::arrow::arrow_reader::{RowSelection, RowSelector};

use super::*;
use crate::infra::{
    query::promql::series::{RunTimes, RunValues},
    storage::series_index::{SeriesColumn, SeriesIndex, SeriesSemantics},
};

/// The most rows one task decodes. A piece costs more to open than a morsel of a column scan (a
/// place to find in its pages and a label set to build for each series), so it is twice as large:
/// with the column scan's 256K rows, a busy querier read 6–7% fewer queries a second.
pub(super) const PIECE_ROWS: usize = 512 * 1024;

/// Series one task reads. A short window takes a few rows of each series, but each still costs a
/// place to find in its page and a label set to build: without this, a metric of many series would
/// be too few rows to be read on more than one thread.
const PIECE_SERIES: usize = 2048;

/// The rows of a file to read of one series.
#[derive(Debug, Clone)]
struct Run {
    /// The place of the series in the index.
    series: usize,
    rows: Range<u64>,
}

impl Run {
    fn len(&self) -> usize {
        (self.rows.end - self.rows.start) as usize
    }
}

/// Some of what a selector selects in one file, in file order.
#[derive(Debug, Clone)]
pub(super) struct Piece {
    index: Arc<SeriesIndex>,
    runs: Vec<Run>,
}

impl Piece {
    /// The rows the piece selects.
    pub(super) fn rows(&self) -> usize {
        self.runs.iter().map(Run::len).sum()
    }

    /// The piece cut between two series after about `most_rows` rows (see
    /// [`morsels`](crate::infra::query::scan::morsels)), and after [`PIECE_SERIES`] series, so
    /// that a metric of many series is decoded on several threads. None when it selects no row.
    pub(super) fn cut(self, most_rows: usize) -> Vec<Piece> {
        let mut pieces = Vec::new();
        let mut runs = Vec::new();
        let mut rows = 0;

        for run in self.runs {
            rows += run.len();
            runs.push(run);

            if rows >= most_rows || runs.len() >= PIECE_SERIES {
                pieces.push(Piece {
                    index: self.index.clone(),
                    runs: std::mem::take(&mut runs),
                });

                rows = 0;
            }
        }

        if !runs.is_empty() {
            pieces.push(Piece {
                index: self.index,
                runs,
            });
        }

        pieces
    }

    /// The rows of the piece, as the reader wants them.
    fn selection(&self) -> RowSelection {
        let mut selectors: Vec<RowSelector> = Vec::new();
        let mut at = 0;

        for run in &self.runs {
            let (rows, count) = (&run.rows, run.len());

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

/// What the selector chooses of a file in `window`, as one piece, which selects no row when the
/// selector chooses no series of the file or no row of one. `None` when the index does not say
/// all the query needs, and the file is read by its label columns: a selected series has a meaning
/// of its own on every row, or the index has a label the query does not read (`columns`).
pub(super) fn chosen(
    index: &Arc<SeriesIndex>,
    selector: &Selector,
    columns: Option<&[String]>,
    window: (i64, i64),
) -> Option<Piece> {
    let known = columns.is_none_or(|columns| {
        index
            .label_columns()
            .iter()
            .all(|label| columns.iter().any(|column| column == label.name()))
    });

    if !known {
        return None;
    }

    let within = index.rows_within(window.0, window.1);
    let mut runs = Vec::new();

    for series in selected(index, &selector.filter, &selector.matchers) {
        if index.semantics(series) == SeriesSemantics::PerRow {
            return None;
        }

        let all = index.rows(series);

        let run = Run {
            series,
            rows: match within.as_ref().map(|within| within.of(series)) {
                Some(kept) => all.start + kept.start..all.start + kept.end,
                None => all,
            },
        };

        if !run.rows.is_empty() {
            runs.push(run);
        }
    }

    Some(Piece {
        index: index.clone(),
        runs,
    })
}

/// The series of `index` the selector selects, in file order: a matcher is asked once about each
/// distinct value of its label, not once per series.
fn selected(index: &SeriesIndex, filter: &MetricFilter, matchers: &Matchers) -> Vec<usize> {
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
    /// Decodes the values of the piece's rows, and their times when the index does not have them,
    /// and gives each series its samples. Returns the rows read.
    pub(super) async fn read_piece<S: SeriesSink>(
        &self,
        object_key: &str,
        size_bytes: u64,
        piece: &Piece,
        builder: &mut SeriesBuilder<'_, S>,
    ) -> Result<u64> {
        let index = &piece.index;
        let mut walk = Walk::new(piece);

        // Values alone, straight from their pages where the file allows.
        if index.has_times() {
            let rows = piece
                .runs
                .iter()
                .map(|run| run.rows.clone())
                .collect::<Vec<_>>();

            let floats = self
                .reader
                .float_rows_from_store(&self.store, object_key, size_bytes, "value", &rows)
                .await?;

            if let Some(mut floats) = floats {
                while let Some(values) = floats.next_rows()? {
                    walk.give(builder, RunValues::Dense(values), None)?;
                }

                return Ok(walk.read);
            }
        }

        let columns: &[&str] = if index.has_times() {
            &["value"]
        } else {
            &["_timestamp", "value"]
        };

        let mut batches = self
            .reader
            .stream_rows_from_store(
                self.store.clone(),
                object_key,
                size_bytes,
                columns,
                piece.selection(),
            )
            .await?;

        while let Some(batch) = batches.next().await {
            let batch = batch?;

            let Some(values) = batch.column_by_name("value") else {
                // A file of rows that carry no value, such as exemplars alone.
                break;
            };

            // Whole numbers may be stored as integers.
            let values = arrow::compute::cast(values, &DataType::Float64)
                .map_err(|error| Error::internal(format!("sample values: {error}")))?;

            let times = batch
                .column_by_name("_timestamp")
                .and_then(|times| times.as_primitive_opt::<TimestampMicrosecondType>());

            let values = RunValues::Arrow(values.as_primitive::<Float64Type>());
            walk.give(builder, values, times.map(|times| &times.values()[..]))?;
        }

        Ok(walk.read)
    }
}

/// Where the rows decoded so far have got to in the runs of a piece.
struct Walk<'a> {
    index: &'a Arc<SeriesIndex>,
    runs: std::slice::Iter<'a, Run>,
    run: Option<&'a Run>,
    /// How many rows of the run the values before held.
    done: usize,
    read: u64,
}

impl<'a> Walk<'a> {
    fn new(piece: &'a Piece) -> Self {
        let mut runs = piece.runs.iter();

        Self {
            index: &piece.index,
            run: runs.next(),
            runs,
            done: 0,
            read: 0,
        }
    }

    /// Gives the series the next rows the piece selects: their values, and their times when the
    /// index does not have them.
    fn give<S: SeriesSink>(
        &mut self,
        builder: &mut SeriesBuilder<'_, S>,
        values: RunValues<'_>,
        times: Option<&[i64]>,
    ) -> Result<()> {
        let index = self.index;
        let mut at = 0;
        self.read += values.len() as u64;

        while at < values.len()
            && let Some(Run { series, rows }) = self.run
        {
            let done = self.done;
            let left = (rows.end - rows.start) as usize - done;
            let count = left.min(values.len() - at);

            let run_times = match index.times(*series) {
                Some(times) => {
                    let first = (rows.start - index.rows(*series).start) as usize;
                    let run = &times[first..first + (rows.end - rows.start) as usize];

                    if done == 0 {
                        builder.expect_run(run);
                    }

                    RunTimes::Indexed {
                        times: &run[done..done + count],
                        from: first + done,
                    }
                }
                None => {
                    let times = times
                        .ok_or_else(|| Error::internal("sample times are not microseconds"))?;

                    RunTimes::Read(&times[at..at + count])
                }
            };

            builder.push_run(index, *series, run_times, values, at..at + count)?;

            at += count;
            self.done += count;

            if count == left {
                self.run = self.runs.next();
                self.done = 0;
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests;
