// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! The memory flushes may take together.
//!
//! Encoding a generation takes more than the generation itself: a sorted copy of each file's rows,
//! the Parquet file and the index archive while they are built, all beside the generation, which
//! queries still read. The buffer's budget counts none of that, and several large streams flushed
//! at once took a small node down. A flush therefore holds a share of a limit of its own while it
//! encodes, sized by its rows, and waits for others when there is not enough left.

use arrow::array::RecordBatch;
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::infra::node_memory;

const MIB: usize = 1024 * 1024;

/// Share of the node's memory the limit is.
const NODE_SHARE: u64 = 4;

/// The limit when the node's memory cannot be read.
const FALLBACK_MIB: u32 = 1024;

/// What the index archive takes while it is built, whatever the number of rows.
const INDEX_MIB: usize = 64;

pub(super) struct FlushMemory {
    permits: Semaphore,
    total_mib: u32,
}

impl FlushMemory {
    /// A quarter of the node's memory.
    pub(super) fn of_node() -> Self {
        let quarter = node_memory::limit_bytes().map_or(FALLBACK_MIB, |bytes| {
            u32::try_from(bytes / NODE_SHARE / MIB as u64).unwrap_or(u32::MAX)
        });

        Self::with_mib(quarter)
    }

    fn with_mib(mib: u32) -> Self {
        let total_mib = mib.clamp(1, Semaphore::MAX_PERMITS.min(u32::MAX as usize) as u32);

        Self {
            permits: Semaphore::new(total_mib as usize),
            total_mib,
        }
    }

    /// Waits until `batch` can be encoded within the limit. The share is held until the result is
    /// dropped. A batch that needs more than the whole limit is encoded alone.
    pub(super) async fn hold(&self, batch: &RecordBatch) -> SemaphorePermit<'_> {
        self.permits
            .acquire_many(needed_mib(batch).min(self.total_mib))
            .await
            .expect("the flush memory limit is never closed")
    }
}

/// The sorted copy, and what the encoders hold: about the rows' size again, and the index.
fn needed_mib(batch: &RecordBatch) -> u32 {
    let mib = batch.get_array_memory_size().div_ceil(MIB) * 2 + INDEX_MIB;
    u32::try_from(mib).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use arrow::{
        array::Int64Array,
        datatypes::{DataType, Field, Schema},
    };

    use super::*;

    fn batch(mib: usize) -> RecordBatch {
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new("n", DataType::Int64, false)])),
            vec![Arc::new(Int64Array::from(vec![0; mib * MIB / 8]))],
        )
        .unwrap()
    }

    #[tokio::test]
    async fn a_flush_waits_while_others_hold_the_memory_it_needs() {
        let memory = FlushMemory::with_mib(300);
        let small = memory.hold(&batch(1)).await;
        let second = memory.hold(&batch(1)).await;

        let third = batch(60);
        let waited = tokio::time::timeout(Duration::from_millis(20), memory.hold(&third)).await;
        assert!(waited.is_err());

        drop((small, second));
        drop(memory.hold(&third).await);
    }

    #[tokio::test]
    async fn a_batch_larger_than_the_limit_is_encoded_alone() {
        let memory = FlushMemory::with_mib(80);
        let large = memory.hold(&batch(40)).await;

        let other = batch(1);
        let waited = tokio::time::timeout(Duration::from_millis(20), memory.hold(&other)).await;
        assert!(waited.is_err());

        drop(large);
        drop(memory.hold(&other).await);
    }
}
