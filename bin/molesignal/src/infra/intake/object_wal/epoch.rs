// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! One writer epoch's WAL: the datasets written under it, the lanes their writes wait in, and the
//! objects not deleted yet.
//!
//! An epoch has `concurrent_objects` lanes, each with one committer writing one object at a time
//! ([`super::group`]). A dataset's writes go to one lane while any of them waits or is being
//! written, so they are committed, and put in its buffer, in the order of their sequences; a
//! dataset with nothing in flight goes to the least busy lane. The lanes take sequences from one
//! counter, so a dataset's sequences grow whichever lanes its writes went through.

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

use domain::storage::{PhysicalDatasetId, WalSequence, WalStreamRow, WalWriterRegistry};
use kernel::{Error, Result};
use parking_lot::Mutex;
use tokio::sync::{OnceCell, oneshot};

use super::{WalAppendPosition, WalStreamIdentity, lease::WriterLease, ledger::Ledger};
use crate::infra::intake::{BufferWriter, DatasetBuffer, RecordBuilder};

/// Appends a batch to the buffer once its WAL object is written. Called under the buffer lock.
pub type ApplyToBuffer =
    Box<dyn FnOnce(&mut RecordBuilder, &BufferWriter, WalSequence) -> anyhow::Result<()> + Send>;

/// One write waiting for its group: the WAL record, and how to put it in the buffer after.
pub struct WalAppend {
    pub payload: Vec<u8>,
    pub buffer: Arc<DatasetBuffer>,
    pub apply: ApplyToBuffer,
}

pub(super) struct Pending {
    pub stream: Arc<StreamLog>,
    pub append: WalAppend,
    pub done: oneshot::Sender<Result<WalAppendPosition>>,
}

/// One dataset of an epoch's WAL.
pub(super) struct StreamLog {
    pub identity: WalStreamIdentity,
    opened: OnceCell<()>,
    /// The lane this dataset's writes go to, and how many of them wait there or are being
    /// written; `None` when none is.
    lane: Mutex<Option<(usize, usize)>>,
}

impl StreamLog {
    /// Records the stream in the registry before its first object, so a takeover can find it.
    pub async fn ensure_open(
        &self,
        registry: &dyn WalWriterRegistry,
        lease: &WriterLease,
    ) -> Result<()> {
        self.opened
            .get_or_try_init(|| async {
                registry
                    .open_stream(&WalStreamRow {
                        organization_id: self.identity.organization_id.clone(),
                        dataset_id: self.identity.dataset_id.clone(),
                        dataset_type: self.identity.dataset_type.clone(),
                        writer_node_id: lease.node_id().clone(),
                        writer_epoch: lease.epoch(),
                        publisher_epoch: lease.epoch(),
                    })
                    .await
                    .map_err(|error| Error::unavailable(format!("open WAL stream: {error}")))
            })
            .await
            .map(|_| ())
    }
}

#[derive(Default)]
struct Queue {
    items: VecDeque<Pending>,
    running: bool,
}

#[derive(Default)]
struct Lane {
    queue: Mutex<Queue>,
    /// Bytes waiting here or being written: how busy the lane is.
    load: AtomicUsize,
}

pub(super) struct EpochLog {
    pub lease: Arc<WriterLease>,
    streams: Mutex<HashMap<PhysicalDatasetId, Arc<StreamLog>>>,
    lanes: Vec<Lane>,
    next_sequence: AtomicU64,
    pub ledger: Mutex<Ledger>,
}

impl EpochLog {
    pub fn new(lease: Arc<WriterLease>, lanes: usize) -> Self {
        Self {
            lease,
            streams: Mutex::new(HashMap::new()),
            lanes: (0..lanes.max(1)).map(|_| Lane::default()).collect(),
            next_sequence: AtomicU64::new(1),
            ledger: Mutex::new(Ledger::default()),
        }
    }

    pub fn stream(&self, identity: &WalStreamIdentity) -> Arc<StreamLog> {
        self.streams
            .lock()
            .entry(identity.dataset_id.clone())
            .or_insert_with(|| {
                Arc::new(StreamLog {
                    identity: identity.clone(),
                    opened: OnceCell::new(),
                    lane: Mutex::new(None),
                })
            })
            .clone()
    }

    /// The datasets written under this epoch.
    pub fn identities(&self) -> Vec<WalStreamIdentity> {
        self.streams
            .lock()
            .values()
            .map(|stream| stream.identity.clone())
            .collect()
    }

    /// Queues a write in its dataset's lane. Returns the lane when no committer runs there and the
    /// caller must start one.
    pub fn submit(&self, pending: Pending) -> Option<usize> {
        let index = self.route(&pending.stream);
        let lane = &self.lanes[index];
        lane.load
            .fetch_add(pending.append.payload.len(), Ordering::Relaxed);

        let mut queue = lane.queue.lock();
        queue.items.push_back(pending);
        (!std::mem::replace(&mut queue.running, true)).then_some(index)
    }

    /// The lane for one more write of `stream`: the one its writes in flight are in, else the
    /// least busy.
    fn route(&self, stream: &StreamLog) -> usize {
        let mut lane = stream.lane.lock();

        if let Some((index, in_flight)) = lane.as_mut() {
            *in_flight += 1;
            return *index;
        }

        let index = self
            .lanes
            .iter()
            .enumerate()
            .min_by_key(|(_, lane)| lane.load.load(Ordering::Relaxed))
            .map_or(0, |(index, _)| index);

        *lane = Some((index, 1));
        index
    }

    /// One write of `stream` is answered: committed and in its buffer, or refused.
    pub fn finish(&self, stream: &StreamLog) {
        let mut lane = stream.lane.lock();

        if let Some((_, in_flight)) = lane.as_mut() {
            *in_flight = in_flight.saturating_sub(1);

            if *in_flight == 0 {
                *lane = None;
            }
        }
    }

    /// The next group of lane `index`, or `None` (and its committer stops) when it is empty.
    pub fn take_group(&self, index: usize, max_bytes: usize) -> Option<Vec<Pending>> {
        let mut queue = self.lanes[index].queue.lock();
        let mut group = Vec::new();
        let mut bytes = 0usize;

        while let Some(next) = queue.items.front() {
            let size = next.append.payload.len();

            if !group.is_empty() && bytes + size > max_bytes {
                break;
            }

            bytes += size;
            group.extend(queue.items.pop_front());
        }

        if group.is_empty() {
            queue.running = false;
            return None;
        }

        Some(group)
    }

    /// A group of `bytes` left lane `index`.
    pub fn unload(&self, index: usize, bytes: usize) {
        self.lanes[index].load.fetch_sub(bytes, Ordering::Relaxed);
    }

    pub fn next_sequence(&self) -> u64 {
        self.next_sequence.fetch_add(1, Ordering::SeqCst)
    }

    pub fn is_idle(&self) -> bool {
        self.lanes.iter().all(|lane| {
            let queue = lane.queue.lock();
            !queue.running && queue.items.is_empty()
        })
    }
}
