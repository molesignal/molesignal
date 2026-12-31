// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! What the Parquet scans of a query's physical plans skipped and read, from the metrics
//! DataFusion keeps on each plan node while it runs.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use datafusion::physical_plan::{ExecutionPlan, metrics::MetricValue};
use serde::Serialize;

use super::QueryStats;

/// The counters named after the scan metric they add up.
#[derive(Debug, Default)]
pub(super) struct Parquet {
    bytes_scanned: AtomicU64,
    file_ranges_pruned: AtomicU64,
    file_ranges_matched: AtomicU64,
    row_groups_pruned: AtomicU64,
    row_groups_matched: AtomicU64,
    pages_pruned: AtomicU64,
    pages_matched: AtomicU64,
    page_rows_pruned: AtomicU64,
    pushdown_rows_pruned: AtomicU64,
    pushdown_rows_matched: AtomicU64,
    metadata_load_nanos: AtomicU64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ParquetSnapshot {
    /// Bytes the scans read from the files, footers included.
    bytes_scanned: u64,
    /// File ranges the scans left out by their statistics, and those they read.
    file_ranges_pruned: u64,
    file_ranges_matched: u64,
    /// Row groups left out by statistics and Bloom filters, and those the statistics kept.
    row_groups_pruned: u64,
    row_groups_matched: u64,
    /// Pages the page index left out and kept, and the rows of those left out.
    pages_pruned: u64,
    pages_matched: u64,
    page_rows_pruned: u64,
    /// Rows the filters pushed into the reader dropped and kept after decoding.
    pushdown_rows_pruned: u64,
    pushdown_rows_matched: u64,
    /// Time spent loading footers and page indexes, summed over the scans' partitions, in
    /// microseconds.
    metadata_load_time: u64,
}

fn load(counter: &AtomicU64) -> u64 {
    counter.load(Ordering::Relaxed)
}

impl Parquet {
    pub(super) fn snapshot(&self) -> ParquetSnapshot {
        ParquetSnapshot {
            bytes_scanned: load(&self.bytes_scanned),
            file_ranges_pruned: load(&self.file_ranges_pruned),
            file_ranges_matched: load(&self.file_ranges_matched),
            row_groups_pruned: load(&self.row_groups_pruned),
            row_groups_matched: load(&self.row_groups_matched),
            pages_pruned: load(&self.pages_pruned),
            pages_matched: load(&self.pages_matched),
            page_rows_pruned: load(&self.page_rows_pruned),
            pushdown_rows_pruned: load(&self.pushdown_rows_pruned),
            pushdown_rows_matched: load(&self.pushdown_rows_matched),
            metadata_load_time: load(&self.metadata_load_nanos) / 1_000,
        }
    }

    fn add(&self, value: &MetricValue) {
        let add = |counter: &AtomicU64, value: usize| {
            counter.fetch_add(value as u64, Ordering::Relaxed);
        };

        match value {
            MetricValue::Count { name, count } => match name.as_ref() {
                "bytes_scanned" => add(&self.bytes_scanned, count.value()),
                "pushdown_rows_pruned" => add(&self.pushdown_rows_pruned, count.value()),
                "pushdown_rows_matched" => add(&self.pushdown_rows_matched, count.value()),
                _ => {}
            },
            MetricValue::PruningMetrics {
                name,
                pruning_metrics: metrics,
            } => match name.as_ref() {
                "files_ranges_pruned_statistics" => {
                    add(&self.file_ranges_pruned, metrics.pruned());
                    add(&self.file_ranges_matched, metrics.matched());
                }
                "row_groups_pruned_statistics" => {
                    add(&self.row_groups_pruned, metrics.pruned());
                    add(&self.row_groups_matched, metrics.matched());
                }
                "row_groups_pruned_bloom_filter" => {
                    add(&self.row_groups_pruned, metrics.pruned());
                }
                "page_index_pages_pruned" => {
                    add(&self.pages_pruned, metrics.pruned());
                    add(&self.pages_matched, metrics.matched());
                }
                "page_index_rows_pruned" => add(&self.page_rows_pruned, metrics.pruned()),
                _ => {}
            },
            MetricValue::Time { name, time } if name == "metadata_load_time" => {
                add(&self.metadata_load_nanos, time.value());
            }
            _ => {}
        }
    }
}

impl QueryStats {
    /// Adds the scan metrics of `plan`, which has run, and of every node under it.
    pub fn add_plan(&self, plan: &Arc<dyn ExecutionPlan>) {
        let mut nodes = vec![plan];

        while let Some(node) = nodes.pop() {
            if let Some(metrics) = node.metrics() {
                for metric in metrics.iter() {
                    self.parquet.add(metric.value());
                }
            }

            nodes.extend(node.children());
        }
    }
}
