// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Counting the rows of Parquet files on their encoded pages, and finding the first of them in
//! time.
//!
//! A count needs no rows, only which of them pass. So nothing is decoded into Arrow arrays: a
//! condition is tested once for each value of a column's dictionary and then looked up by code, a
//! text is searched in the decompressed page as it lies there, and a page the index proves to pass
//! or to fail as a whole is not read. What a page says is kept as one flag a row; the condition on
//! the smallest column goes first, and a page without a flagged row left is not read for the
//! conditions after it.
//!
//! The rows are cut into units that the query's partitions take one after another, so that all of
//! them stay busy to the end whatever the files are like.
//!
//! Only flat columns of integers and texts in plain and dictionary encoding are read this way. A
//! file with anything else in the columns a scan names is left to DataFusion, see [`count`].

mod column;
mod condition;
mod delta;
mod encoding;
mod file;
mod first;
mod tally;
#[cfg(test)]
mod tests;
mod unit;

use std::{ops::Range, sync::Arc};

use datafusion::{
    datasource::physical_plan::parquet::metadata::DFParquetMetadata,
    error::{DataFusionError, Result},
};
use file::{File, Run, joined};
pub(crate) use first::{First, first_rows};
use futures::{StreamExt, TryStreamExt, future::try_join_all, stream};
use kernel::time::TimeRange;
use object_store::{ObjectMeta, ObjectStore};
use parquet::{arrow::arrow_reader::RowSelection, file::metadata::ParquetMetaData};
pub(crate) use tally::{Bars, Counted};
use unit::Unit;

use super::{
    contains::Search,
    executor,
    parquet_table::{FOOTER_READ_BYTES, ParquetMetadataCache},
};

/// The most rows of a unit: large enough that opening its columns costs little next to reading
/// them, small enough that no partition is left with much more to do than the others.
const UNIT_ROWS: usize = 256 * 1024;

/// The fewest rows worth a unit of their own.
const MIN_UNIT_ROWS: usize = 16 * 1024;

/// Which rows to count, and by what.
#[derive(Clone)]
pub(crate) struct Scan {
    /// Of the row time, `[start, end)`.
    pub window: TimeRange,
    /// `(column, the text it equals)`.
    pub equal: Vec<(String, String)>,
    /// `(column, what it holds)`.
    pub contains: Vec<(String, Arc<Search>)>,
    /// `(column, the integers it may be, both ends included)`.
    pub integers: Vec<(String, std::ops::RangeInclusive<i64>)>,
    pub tally: Tally,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Tally {
    Rows,
    /// By the values of a text column.
    Values(String),
    /// By bars of the row time; with a column of levels, the rows of level `ERROR` apart, in any
    /// case.
    Bars(Bars, Option<String>),
}

/// A file to count in.
pub(crate) struct ScannedFile {
    pub object: ObjectMeta,
    /// Every row's time lies in the window.
    pub inside: bool,
    /// The only rows that can pass, when something else has told already.
    pub selection: Option<RowSelection>,
}

/// Counts the rows of `files` that pass `scan`, `width` units at a time. The second answer tells
/// for each file whether it was counted; one that was not has a column this module does not read.
pub(crate) async fn count(
    store: Arc<dyn ObjectStore>,
    cache: &ParquetMetadataCache,
    files: Vec<ScannedFile>,
    scan: &Scan,
    width: usize,
) -> Result<(Counted, Vec<bool>)> {
    let width = width.max(1);
    let opened = open(store.clone(), cache, files, scan).await?;
    let taken = opened.iter().map(Option::is_some).collect();

    // Only what the page index leaves is shared out, so a window that cuts a large file is too.
    let left: Vec<(Arc<File>, Vec<Run>)> = opened
        .into_iter()
        .flatten()
        .map(|file| {
            let runs = file.runs();
            (file, runs)
        })
        .collect();

    let rows: usize = left
        .iter()
        .flat_map(|(_, runs)| runs)
        .map(|run| run.rows.len())
        .sum();
    let unit_rows = (rows / (width * 4)).clamp(MIN_UNIT_ROWS, UNIT_ROWS);

    // A unit holds a flag for each of its rows: only those being counted exist.
    let units = left.into_iter().flat_map(move |(file, runs)| {
        joined(runs, unit_rows)
            .into_iter()
            .filter_map(move |run| Unit::of(&file, run))
    });

    let counted = stream::iter(units)
        .map(|unit| {
            let store = store.clone();
            let task = executor::spawn(async move { unit.count(store.as_ref()).await });

            async move {
                task.await
                    .map_err(|error| DataFusionError::External(Box::new(error)))?
            }
        })
        .buffer_unordered(width)
        .try_fold(Counted::default(), |mut all, counted| async move {
            all.add(counted);
            Ok(all)
        })
        .await?;

    Ok((counted, taken))
}

/// The files with their footers read; `None` for one with a column that is not read here.
async fn open(
    store: Arc<dyn ObjectStore>,
    cache: &ParquetMetadataCache,
    files: Vec<ScannedFile>,
    scan: &Scan,
) -> Result<Vec<Option<Arc<File>>>> {
    let footers: Vec<Arc<ParquetMetaData>> = try_join_all(files.iter().map(|file| {
        let store = store.clone();

        async move {
            DFParquetMetadata::new(store.as_ref(), &file.object)
                .with_file_metadata_cache(Some(cache.clone()))
                .with_metadata_size_hint(Some(FOOTER_READ_BYTES))
                .fetch_metadata()
                .await
        }
    }))
    .await?;

    Ok(files
        .into_iter()
        .zip(footers)
        .map(|(file, footer)| File::open(file, footer, scan).map(Arc::new))
        .collect())
}

/// `rows` cut after about `unit_rows` rows each, only at `starts`, which are in ascending order.
fn cut(
    rows: Range<usize>,
    unit_rows: usize,
    starts: impl Iterator<Item = usize>,
) -> Vec<Range<usize>> {
    let mut units = Vec::new();
    let mut from = rows.start;

    for start in starts {
        if start >= from + unit_rows && start < rows.end {
            units.push(from..start);
            from = start;
        }
    }

    if from < rows.end {
        units.push(from..rows.end);
    }

    units
}
