// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Morsels: the runs of rows a query's threads read one at a time. SQL scans, counts on encoded
//! pages and PromQL's sample reads cut their files the same way here, so a query is spread over
//! its threads alike whichever engine runs it:
//!
//! - files go in runs by time ([`time_runs`]): each run comes before the next, and the files of a
//!   run overlap, so whoever needs rows in time order reads a run on its own;
//! - a scan of `rows` over `width` threads reads morsels of [`morsel_rows`] rows, at most what a
//!   morsel of its reader is worth, cut only where the reader allows it (a page, a block, a
//!   series), so that two morsels decode no page twice;
//! - a scan with a fixed number of partitions shares them out by rows ([`allocate`]) and cuts
//!   each file into its share ([`cut_selection`]).

use std::ops::Range;

use kernel::time::TimeRange;
use parquet::arrow::arrow_reader::{RowSelection, RowSelector};

use crate::infra::storage::filters::BLOCK_ROWS;

/// The fewest rows worth a morsel of their own: fewer cost about as much to open as to read.
pub const MIN_MORSEL_ROWS: usize = 16 * BLOCK_ROWS;

/// The most rows of a morsel of a column scan: large enough that opening its columns costs little
/// next to reading them, small enough that no thread is left with much more to do than the others.
pub const MAX_MORSEL_ROWS: usize = 256 * BLOCK_ROWS;

/// Morsels for each thread: a thread that finishes early takes another one.
const MORSELS_PER_THREAD: usize = 4;

/// The threads a query reads with: `parallelism` (`[querier].concurrency`), or as many as the
/// machine has when it is 0.
pub fn width(parallelism: usize) -> usize {
    match parallelism {
        0 => std::thread::available_parallelism().map_or(1, usize::from),
        width => width,
    }
}

/// The rows of a morsel when `rows` are read by `width` threads, and a morsel of the reader is
/// worth at most `most` rows ([`MAX_MORSEL_ROWS`] for a column scan).
pub fn morsel_rows(rows: usize, width: usize, most: usize) -> usize {
    (rows / (width.max(1) * MORSELS_PER_THREAD)).clamp(MIN_MORSEL_ROWS, most.max(MIN_MORSEL_ROWS))
}

/// Files, in order of their first times, in runs by the times they span: each row of a run comes
/// before every row of the runs after it, and a file overlaps another of its run.
pub fn time_runs(spans: impl IntoIterator<Item = TimeRange>) -> Vec<Range<usize>> {
    let mut runs: Vec<Range<usize>> = Vec::new();
    let mut end = i64::MIN;

    for (at, span) in spans.into_iter().enumerate() {
        match runs.last_mut() {
            Some(run) if span.start.0 <= end => run.end = at + 1,
            _ => runs.push(at..at + 1),
        }

        end = end.max(span.end.0);
    }

    runs
}

/// `files` cut into the `runs` they fill, from the first; the runs past the last file are left
/// out.
pub fn in_runs<T>(files: Vec<T>, runs: &[Range<usize>]) -> Vec<Vec<T>> {
    let mut files = files.into_iter();

    runs.iter()
        .map(|run| files.by_ref().take(run.len()).collect::<Vec<_>>())
        .take_while(|run| !run.is_empty())
        .collect()
}

/// `rows` cut after about `most` rows each, only at `starts`, which are in ascending order.
pub fn cut_at(
    rows: Range<usize>,
    most: usize,
    starts: impl Iterator<Item = usize>,
) -> Vec<Range<usize>> {
    let mut morsels = Vec::new();
    let mut from = rows.start;

    for start in starts {
        if start >= from + most && start < rows.end {
            morsels.push(from..start);
            from = start;
        }
    }

    if from < rows.end {
        morsels.push(from..rows.end);
    }

    morsels
}

/// How many morsels each file of `rows` rows gets: `width` in all at most, at least one each. The
/// next morsel goes to the file whose morsels are the largest, while they keep
/// [`MIN_MORSEL_ROWS`] each.
pub fn allocate(rows: &[usize], width: usize) -> Vec<usize> {
    let mut counts = vec![1; rows.len()];

    for _ in rows.len()..width {
        let largest = (0..rows.len())
            .filter(|&file| rows[file] / (counts[file] + 1) >= MIN_MORSEL_ROWS)
            .max_by(|&left, &right| {
                (rows[left] * counts[right])
                    .cmp(&(rows[right] * counts[left]))
                    .then(right.cmp(&left))
            });

        let Some(file) = largest else {
            break;
        };

        counts[file] += 1;
    }

    counts
}

/// `selection`, over every row of a file whose row groups hold `group_rows` rows each, cut into
/// `count` morsels that select about as many rows each. A morsel selects only in its own run of
/// the file's rows; the runs follow each other, and each starts on a block of the row group it
/// begins in, so that morsels of a file with block filters share no page. A morsel that would
/// select no row is left out.
pub fn cut_selection(
    selection: &RowSelection,
    group_rows: &[usize],
    count: usize,
) -> Vec<RowSelection> {
    let total: usize = group_rows.iter().sum();
    let selected = selection.row_count();

    if count <= 1 || selected == 0 {
        return vec![selection.clone()];
    }

    let mut bounds = vec![0];
    bounds.extend(
        (1..count)
            .map(|morsel| block_start(group_rows, row_of(selection, selected * morsel / count))),
    );
    bounds.push(total);

    bounds
        .windows(2)
        .filter(|run| run[0] < run[1])
        .map(|run| {
            selection.intersection(&RowSelection::from(vec![
                RowSelector::skip(run[0]),
                RowSelector::select(run[1] - run[0]),
                RowSelector::skip(total - run[1]),
            ]))
        })
        .filter(RowSelection::selects_any)
        .collect()
}

/// The row of the file that holds the selected row numbered `target`, counting from 0.
fn row_of(selection: &RowSelection, target: usize) -> usize {
    let mut row = 0;
    let mut seen = 0;

    for selector in selection.iter() {
        if !selector.skip {
            if seen + selector.row_count > target {
                return row + (target - seen);
            }

            seen += selector.row_count;
        }

        row += selector.row_count;
    }

    row
}

/// `row` moved to the nearest start of a block of the row group holding it, or to that group's end.
fn block_start(group_rows: &[usize], row: usize) -> usize {
    let mut start = 0;

    for &rows in group_rows {
        if row < start + rows {
            let offset = (row - start + BLOCK_ROWS / 2) / BLOCK_ROWS * BLOCK_ROWS;
            return start + offset.min(rows);
        }

        start += rows;
    }

    start
}

#[cfg(test)]
mod tests;
