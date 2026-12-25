// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Group commit of a node's WAL.
//!
//! Each lane of the epoch ([`super::epoch`]) has one committer writing one object at a time.
//! Writes that arrive while an object is being written wait in the lane and go into its next
//! object together, up to `max_group_bytes`, whichever datasets they belong to: no fixed window,
//! so a lone write is not delayed, and a node writes a few objects per round trip however many
//! datasets it takes in. Every write in an object shares its sequence; the object holds one
//! section of records per dataset.
//!
//! Once the object is written, and only while the writer's lease holds, the committer appends
//! each write to its buffer under the buffer's lock and then answers the writer. A dataset's
//! writes stay in one lane while any is in flight, so a flush generation only ever covers
//! sequences whose objects exist.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use bytes::Bytes;
use domain::storage::{PhysicalDatasetId, WalSequence};
use kernel::Error;
use object_store::{ObjectStore, ObjectStoreExt, PutPayload, path::Path};
use postgres::cipher::CipherRootKey;

use super::{
    WalAppendPosition,
    epoch::{EpochLog, Pending},
    frame, metrics as wal_metrics,
};
use crate::infra::storage::layout::StorageLayout;

/// What every committer shares.
pub(super) struct CommitContext {
    pub store: Arc<dyn ObjectStore>,
    pub cipher: Option<CipherRootKey>,
    pub max_group_bytes: usize,
    pub put_timeout: Duration,
    pub put_attempts: u32,
}

/// Writes the groups of lane `lane` until it is empty.
pub(super) async fn run(context: Arc<CommitContext>, log: Arc<EpochLog>, lane: usize) {
    while let Some(group) = log.take_group(lane, context.max_group_bytes) {
        let bytes = group
            .iter()
            .map(|pending| pending.append.payload.len())
            .sum();

        commit(&context, &log, group).await;
        log.unload(lane, bytes);
    }
}

async fn commit(context: &CommitContext, log: &EpochLog, group: Vec<Pending>) {
    let started = Instant::now();
    let sequence = log.next_sequence();
    let key = StorageLayout::wal_object_key(log.lease.epoch().0, sequence);
    let path = Path::from(key.as_str());

    let encoded = {
        let sections = sections(&group);

        frame::encode_sections(&sections, context.cipher.as_ref()).map(|body| {
            let datasets: Vec<PhysicalDatasetId> =
                sections.iter().map(|(id, _)| (*id).clone()).collect();

            (Bytes::from(body), datasets)
        })
    };

    let (body, datasets) = match encoded {
        Ok(encoded) => encoded,
        Err(error) => {
            let message = format!("encode WAL object: {error}");
            fail(log, group, || Error::internal(message.clone()));
            return;
        }
    };

    let bytes = body.len();

    // Remembered before the write: a write that times out may still land, and is deleted later.
    log.ledger
        .lock()
        .remember(sequence, path.clone(), datasets.iter());

    if let Err(error) = put(context, &path, body).await {
        wal_metrics::observe_group(wal_metrics::STORE_ERROR, started.elapsed().as_secs_f64(), 0);
        let message = format!("write WAL object {path}: {error}");
        fail(log, group, || Error::unavailable(message.clone()));
        return;
    }

    // Past the lease, a takeover may already be reading this writer's objects: what was not
    // acknowledged by now is never acknowledged.
    if !log.lease.is_valid() {
        wal_metrics::observe_group(wal_metrics::LEASE_LOST, started.elapsed().as_secs_f64(), 0);
        fail(log, group, || {
            Error::unavailable("WAL writer lease lapsed before the write was acknowledged")
        });
        return;
    }

    wal_metrics::observe_group(wal_metrics::OK, started.elapsed().as_secs_f64(), bytes);
    wal_metrics::observe_group_datasets(datasets.len());

    let position = WalAppendPosition {
        writer_epoch: log.lease.epoch(),
        sequence: WalSequence(sequence),
    };

    apply(log, group, position).await;
}

/// The group's records by dataset, each dataset's in the order they were queued.
fn sections(group: &[Pending]) -> Vec<(&PhysicalDatasetId, Vec<&[u8]>)> {
    let mut sections: Vec<(&PhysicalDatasetId, Vec<&[u8]>)> = Vec::new();
    let mut index: HashMap<&PhysicalDatasetId, usize> = HashMap::new();

    for pending in group {
        let dataset = &pending.stream.identity.dataset_id;

        let at = *index.entry(dataset).or_insert_with(|| {
            sections.push((dataset, Vec::new()));
            sections.len() - 1
        });

        sections[at].1.push(pending.append.payload.as_slice());
    }

    sections
}

/// Appends the group to the buffers it names, in order, each buffer under its lock once.
async fn apply(log: &EpochLog, group: Vec<Pending>, position: WalAppendPosition) {
    let writer = log.lease.writer();
    let mut remaining = group;

    while let Some(first) = remaining.first() {
        let buffer = first.append.buffer.clone();

        let (same, rest): (Vec<Pending>, Vec<Pending>) = remaining
            .into_iter()
            .partition(|pending| Arc::ptr_eq(&pending.append.buffer, &buffer));

        let mut records = buffer.records().lock().await;

        for pending in same {
            let result = (pending.append.apply)(&mut records, &writer, position.sequence)
                .map(|()| position)
                .map_err(|error| Error::internal(format!("buffer push: {error}")));

            log.finish(&pending.stream);
            let _ = pending.done.send(result);
        }

        drop(records);
        remaining = rest;
    }
}

fn fail(log: &EpochLog, group: Vec<Pending>, error: impl Fn() -> Error) {
    for pending in group {
        log.finish(&pending.stream);
        let _ = pending.done.send(Err(error()));
    }
}

async fn put(context: &CommitContext, path: &Path, body: Bytes) -> anyhow::Result<()> {
    let attempts = context.put_attempts.max(1);
    let mut last_error = String::new();

    for attempt in 0..attempts {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(100 << attempt.min(5))).await;
        }

        let write = context.store.put(path, PutPayload::from(body.clone()));

        match tokio::time::timeout(context.put_timeout, write).await {
            Ok(Ok(_)) => return Ok(()),
            Ok(Err(error)) => last_error = error.to_string(),
            Err(_) => last_error = format!("timed out after {:?}", context.put_timeout),
        }
    }

    Err(anyhow::anyhow!(
        "{attempts} attempts failed, last: {last_error}"
    ))
}
