// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! The memory of the traces a sink holds, from its queue until they are written.
//!
//! A queue counted in traces says little about memory, as a trace has one span or a thousand.
//! Each queued trace takes its size out of a fixed amount and gives it back once written. When
//! none is left, a lossless sink's producer waits: it stops reading candidates, their queue fills,
//! and senders are refused.

use std::sync::Arc;

use signals::tail_sampling::{DecidedTrace, span_bytes};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const KIB: usize = 1024;

pub(super) struct SinkMemory {
    permits: Arc<Semaphore>,
    total_kib: u32,
}

impl SinkMemory {
    pub(super) fn new(bytes: usize) -> Self {
        let total_kib = u32::try_from(bytes / KIB).unwrap_or(u32::MAX).max(1);

        Self {
            permits: Arc::new(Semaphore::new(total_kib as usize)),
            total_kib,
        }
    }

    /// Waits for room for `trace`. A trace larger than the whole amount is let in alone.
    pub(super) async fn hold(&self, trace: &DecidedTrace) -> Option<OwnedSemaphorePermit> {
        self.permits
            .clone()
            .acquire_many_owned(self.needed_kib(trace))
            .await
            .ok()
    }

    /// Room for `trace` if there is some now.
    pub(super) fn try_hold(&self, trace: &DecidedTrace) -> Option<OwnedSemaphorePermit> {
        self.permits
            .clone()
            .try_acquire_many_owned(self.needed_kib(trace))
            .ok()
    }

    fn needed_kib(&self, trace: &DecidedTrace) -> u32 {
        let bytes: usize = trace.spans.iter().map(span_bytes).sum();

        u32::try_from(bytes.div_ceil(KIB))
            .unwrap_or(u32::MAX)
            .clamp(1, self.total_kib)
    }
}
