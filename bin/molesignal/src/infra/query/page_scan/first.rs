// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! The first rows in time of those that pass a scan, newest or oldest first. Only their places are
//! found here, from the columns the conditions name and the row time: whoever reads the rows then
//! reads the pages these lie in and no others.

use std::{cmp::Reverse, sync::Arc};

use datafusion::error::{DataFusionError, Result};
use futures::{StreamExt, TryStreamExt, stream};
use object_store::ObjectStore;

use super::{MIN_UNIT_ROWS, Scan, ScannedFile, open, unit::Unit};
use crate::infra::query::{executor, parquet_table::ParquetMetadataCache};

/// Most units looked at in one round, for each partition of the query.
const MAX_ROUND: usize = 16;

/// How many rows to find, and from which end of the time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct First {
    pub newest: bool,
    pub rows: usize,
}

/// A row found: its time, the file it is in and its place there.
type Found = (i64, usize, u64);

/// The places of the first rows of `files` that pass `scan`, for each file in ascending order,
/// `width` units at a time. Rows of the same time as the last one are all among them, so that
/// whoever reads them can order them by something else. `None` when a file has a column this
/// module does not read.
pub(crate) async fn first_rows(
    store: Arc<dyn ObjectStore>,
    cache: &ParquetMetadataCache,
    files: Vec<ScannedFile>,
    scan: &Scan,
    first: First,
    width: usize,
) -> Result<Option<Vec<Vec<u64>>>> {
    let count = files.len();

    let opened = open(store.clone(), cache, files, scan)
        .await?
        .into_iter()
        .map(|file| {
            let file = file?;
            let time = file.time()?;
            Some((file, time))
        })
        .collect::<Option<Vec<_>>>();

    let Some(opened) = opened else {
        return Ok(None);
    };

    // Units nearest the end asked for come first; one that may lie anywhere before all others.
    let mut units = Vec::new();

    for (index, (file, time)) in opened.iter().enumerate() {
        for run in file.runs(MIN_UNIT_ROWS) {
            let bound = file.bound(&run, *time, first.newest);
            units.push((bound, index, run));
        }
    }

    match first.newest {
        true => units.sort_by_key(|(bound, ..)| Reverse(bound.unwrap_or(i64::MAX))),
        false => units.sort_by_key(|(bound, ..)| bound.unwrap_or(i64::MIN)),
    }

    let width = width.max(1);
    let mut units = units.into_iter().peekable();
    let mut found: Vec<Found> = Vec::new();
    let mut last: Option<i64> = None;

    // One unit is often enough; the more it takes, the more are looked at together.
    let mut round = 1;

    loop {
        // A unit that starts past the last row found holds none before it, nor do those after it.
        let near = |bound: Option<i64>| match (last, bound) {
            (Some(last), Some(bound)) if first.newest => bound >= last,
            (Some(last), Some(bound)) => bound <= last,
            _ => true,
        };

        let mut tasks = Vec::new();

        while tasks.len() < round
            && let Some((_, index, run)) = units.next_if(|(bound, ..)| near(*bound))
        {
            let (file, time) = &opened[index];

            let Some(unit) = Unit::of(file, run) else {
                continue;
            };

            let store = store.clone();
            let time = *time;

            tasks.push(async move {
                let timed = executor::spawn(async move { unit.timed(store.as_ref(), time).await })
                    .await
                    .map_err(|error| DataFusionError::External(Box::new(error)))??;

                Ok::<_, DataFusionError>((index, timed))
            });
        }

        if tasks.is_empty() {
            break;
        }

        let timed: Vec<_> = stream::iter(tasks)
            .buffer_unordered(width)
            .try_collect()
            .await?;

        for (index, timed) in timed {
            found.extend(timed.into_iter().map(|(time, row)| (time, index, row)));
        }

        last = keep_first(&mut found, first);
        round = (round * 2).clamp(width, width * MAX_ROUND);
    }

    let mut rows = vec![Vec::new(); count];

    for (_, file, row) in found {
        rows[file].push(row);
    }

    rows.iter_mut().for_each(|rows| rows.sort_unstable());
    Ok(Some(rows))
}

/// Keeps the first rows of `found` and those of the same time as the last of them, whose time is
/// returned; `None` while there are too few.
fn keep_first(found: &mut Vec<Found>, first: First) -> Option<i64> {
    let index = first.rows.checked_sub(1)?;

    if index >= found.len() {
        return None;
    }

    let (_, (last, ..), _) = match first.newest {
        true => found.select_nth_unstable_by_key(index, |(time, ..)| Reverse(*time)),
        false => found.select_nth_unstable_by_key(index, |(time, ..)| *time),
    };

    let last = *last;

    found.retain(|(time, ..)| match first.newest {
        true => *time >= last,
        false => *time <= last,
    });

    Some(last)
}
