// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! What one query read, for a caller that asks (`POST /api/v1/query?stats=true`): how many files
//! the window held and how many each pruning step left, which path answered the rest, the object
//! reads it made and what the Parquet scans skipped.
//!
//! The counters travel with the task that runs the query ([`scope`]). The places that make a
//! query's decisions run on that task and look them up with [`current`]; reads that run elsewhere,
//! on the query threads, count through what was handed to them when the query was planned: the
//! organization's store ([`crate::infra::storage::org_scoped_store`]) and the physical plan,
//! whose metrics are added once it has run ([`QueryStats::add_plan`]). Outside a scope nothing is
//! counted and nothing is allocated.

use std::{
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use domain::storage::QueryFile;
use serde::Serialize;

mod plan;

tokio::task_local! {
    static STATS: Arc<QueryStats>;
}

/// Runs `future` counting what the query it runs reads into `stats`.
pub async fn scope<F: Future>(stats: Arc<QueryStats>, future: F) -> F::Output {
    STATS.scope(stats, future).await
}

/// The counters of the query running on this task, if its caller asked for them.
pub fn current() -> Option<Arc<QueryStats>> {
    STATS.try_with(Arc::clone).ok()
}

/// Records the files left after `stage` when the query counts.
pub fn files(stats: Option<&QueryStats>, stage: Stage, files: &[QueryFile]) {
    if let Some(stats) = stats {
        stats.files(stage, files);
    }
}

/// Records `count` files answered for by `path` when the query counts.
pub fn path(stats: Option<&QueryStats>, path: Path, count: usize) {
    if let Some(stats) = stats {
        stats.path(path, count);
    }
}

/// The steps that leave files out of a query before any is read, in order.
#[derive(Debug, Clone, Copy)]
pub enum Stage {
    /// The files of the window, as the catalog lists them.
    Candidates,
    /// Left by shards, file filters and column statistics.
    AfterFilters,
    /// Left by the full-text index.
    AfterIndex,
    /// Left to read once the counts that need no data have been taken.
    ToRead,
}

/// The paths that answer for files without a plain Parquet scan, or that read them their own way.
#[derive(Debug, Clone, Copy)]
pub enum Path {
    /// Counted from the catalog's row counts, the minute counts or the index, no data read.
    Counted,
    /// Counted on their encoded pages.
    PageScan,
    /// The first rows of a page located on the encoded pages.
    Located,
    /// Read newest first a page at a time.
    Paging,
    /// PromQL: read through the file's series index.
    SeriesIndex,
    /// PromQL: read on the pages the metric and its equality matchers select.
    SamplePages,
    /// PromQL: overlapping files folded one after another on the query threads.
    Overlapping,
}

/// One query's counters.
#[derive(Debug, Default)]
pub struct QueryStats {
    files: Mutex<Files>,
    paths: Mutex<Paths>,
    object_reads: AtomicU64,
    object_read_bytes: AtomicU64,
    parquet: plan::Parquet,
}

/// Files and their bytes at each [`Stage`]; a stage the query did not go through stays out.
#[derive(Debug, Default, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Files {
    #[serde(skip_serializing_if = "Option::is_none")]
    candidates: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    candidate_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    after_filters: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    after_index: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    to_read: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    to_read_bytes: Option<u64>,
}

/// Files each [`Path`] answered for.
#[derive(Debug, Default, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Paths {
    counted: u64,
    page_scan: u64,
    located: u64,
    paging: u64,
    series_index: u64,
    sample_pages: u64,
    overlapping: u64,
}

/// What a query read, as the response carries it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    files: Files,
    paths: Paths,
    /// Requests to object storage, the node's range cache included, and the bytes they returned.
    object_reads: u64,
    object_read_bytes: u64,
    parquet: plan::ParquetSnapshot,
}

fn add(slot: &mut Option<u64>, value: u64) {
    *slot = Some(slot.unwrap_or(0).saturating_add(value));
}

impl QueryStats {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// `files` are what is left after `stage`. A query that goes through a stage more than once,
    /// a PromQL selector per stream, adds up.
    pub fn files(&self, stage: Stage, files: &[QueryFile]) {
        let count = files.len() as u64;
        let bytes = files.iter().map(|file| file.size_bytes).sum::<u64>();
        let mut recorded = self.files.lock().expect("stats lock");

        match stage {
            Stage::Candidates => {
                add(&mut recorded.candidates, count);
                add(&mut recorded.candidate_bytes, bytes);
            }
            Stage::AfterFilters => add(&mut recorded.after_filters, count),
            Stage::AfterIndex => add(&mut recorded.after_index, count),
            Stage::ToRead => {
                add(&mut recorded.to_read, count);
                add(&mut recorded.to_read_bytes, bytes);
            }
        }
    }

    /// `count` files were answered for by `path`.
    pub fn path(&self, path: Path, count: usize) {
        let count = count as u64;
        let mut paths = self.paths.lock().expect("stats lock");

        let slot = match path {
            Path::Counted => &mut paths.counted,
            Path::PageScan => &mut paths.page_scan,
            Path::Located => &mut paths.located,
            Path::Paging => &mut paths.paging,
            Path::SeriesIndex => &mut paths.series_index,
            Path::SamplePages => &mut paths.sample_pages,
            Path::Overlapping => &mut paths.overlapping,
        };

        *slot = slot.saturating_add(count);
    }

    /// One request to object storage that returned `bytes`.
    pub fn object_read(&self, bytes: u64) {
        self.object_reads.fetch_add(1, Ordering::Relaxed);
        self.object_read_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            files: self.files.lock().expect("stats lock").clone(),
            paths: self.paths.lock().expect("stats lock").clone(),
            object_reads: self.object_reads.load(Ordering::Relaxed),
            object_read_bytes: self.object_read_bytes.load(Ordering::Relaxed),
            parquet: self.parquet.snapshot(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_query_counts_only_inside_its_scope() {
        assert!(current().is_none());

        let stats = QueryStats::new();

        scope(stats.clone(), async {
            let counters = current().expect("in scope");
            counters.object_read(100);
            counters.object_read(20);
            counters.path(Path::PageScan, 3);
        })
        .await;

        let snapshot = serde_json::to_value(stats.snapshot()).unwrap();

        assert_eq!(snapshot["objectReads"], 2);
        assert_eq!(snapshot["objectReadBytes"], 120);
        assert_eq!(snapshot["paths"]["pageScan"], 3);
        assert!(current().is_none());
    }

    #[test]
    fn a_stage_the_query_skipped_stays_out() {
        let stats = QueryStats::new();
        stats.files(Stage::Candidates, &[]);
        stats.files(Stage::ToRead, &[]);

        let files = serde_json::to_value(stats.snapshot()).unwrap()["files"].clone();

        assert_eq!(files["candidates"], 0);
        assert_eq!(files["toRead"], 0);
        assert!(files.get("afterIndex").is_none());
    }
}
