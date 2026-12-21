// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! What a sink's queue and worker are doing, for the system page.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use parking_lot::RwLock;
use serde::Serialize;

#[derive(Debug, Default)]
pub struct TraceSinkHealth {
    pub(super) queue_depth: AtomicUsize,
    pub(super) queue_capacity: AtomicUsize,
    pub(super) queued_spans: AtomicUsize,
    pub(super) in_flight_spans: AtomicUsize,
    pub(super) exported_spans: AtomicU64,
    pub(super) failed_batches: AtomicU64,
    pub(super) dropped_spans: AtomicU64,
    pub(super) retries: AtomicU64,
    pub(super) degraded: AtomicBool,
    pub(super) last_error: RwLock<Option<String>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceSinkHealthSnapshot {
    pub queue_depth: usize,
    pub queue_capacity: usize,
    pub queued_spans: usize,
    pub in_flight_spans: usize,
    pub exported_spans: u64,
    pub failed_batches: u64,
    pub dropped_spans: u64,
    pub retries: u64,
    pub degraded: bool,
    pub last_error: Option<String>,
}

impl TraceSinkHealth {
    pub(super) fn with_capacity(capacity: usize) -> Self {
        Self {
            queue_capacity: AtomicUsize::new(capacity),
            ..Self::default()
        }
    }

    pub fn snapshot(&self) -> TraceSinkHealthSnapshot {
        TraceSinkHealthSnapshot {
            queue_depth: self.queue_depth.load(Ordering::Relaxed),
            queue_capacity: self.queue_capacity.load(Ordering::Relaxed),
            queued_spans: self.queued_spans.load(Ordering::Relaxed),
            in_flight_spans: self.in_flight_spans.load(Ordering::Relaxed),
            exported_spans: self.exported_spans.load(Ordering::Relaxed),
            failed_batches: self.failed_batches.load(Ordering::Relaxed),
            dropped_spans: self.dropped_spans.load(Ordering::Relaxed),
            retries: self.retries.load(Ordering::Relaxed),
            degraded: self.degraded.load(Ordering::Relaxed),
            last_error: self.last_error.read().clone(),
        }
    }

    pub(super) fn fail(&self, error: impl Into<String>) {
        self.degraded.store(true, Ordering::Release);
        *self.last_error.write() = Some(error.into());
    }
}
