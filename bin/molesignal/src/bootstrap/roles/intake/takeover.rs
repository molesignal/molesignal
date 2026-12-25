// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Taking over the WAL of writers whose lease lapsed: a node that crashed, lost its disk, was
//! partitioned away, or drained without flushing everything.
//!
//! Every intake node runs a round each `takeover_interval_secs`:
//!
//! 1. Fence every writer whose lease lapsed. A fenced writer never publishes again, and it had
//!    stopped acknowledging before the lease could lapse.
//! 2. List the streams whose publisher is fenced. A writer's datasets share its objects, so a node
//!    takes the writers it owns by rendezvous hashing among the live intake nodes, every stream of
//!    them at once, plus any stream it claimed earlier and did not finish.
//! 3. Claim the streams (their publisher becomes this node's epoch), read the committed
//!    checkpoints, then read the writer's objects once, in sequence order, and publish each
//!    claimed dataset's records past its checkpoint under the original `(node, epoch)`
//!    ([`publish`]). Flush ids are deterministic, so a retried publication is a no-op, and the
//!    catalog refuses a fenced or superseded publisher, so two publishers never both commit.
//! 4. Close the streams published. Once a fenced writer has no stream left, delete what is left
//!    under its prefixes and forget it.
//!
//! A takeover that fails half-way keeps its claims and resumes from the checkpoints next round. A
//! takeover node that dies is itself fenced, and its claims move on to the next node.

mod publish;

use std::{sync::Arc, time::Duration};

use domain::storage::{OrphanedStreams, WalStreamRow, WriterEpoch};
use futures::TryStreamExt;
use kernel::{Error, Result};
use object_store::path::Path;
use tokio::task::JoinHandle;

use self::publish::Outcome;
use super::IntakeWorker;
use crate::{
    app::{cluster::WorkOwnership, trace::durable},
    infra::{
        intake::object_wal::{self, metrics as wal_metrics},
        storage::layout::StorageLayout,
    },
};

/// Streams looked at in one round.
const STREAMS_PER_ROUND: u32 = 256;

/// Finished writers whose objects one round deletes.
const FINISHED_PER_ROUND: u32 = 16;

/// What one round did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TakeoverRound {
    /// Writers fenced because their lease lapsed.
    pub fenced: u64,
    /// Streams published and closed.
    pub streams: usize,
    /// Rows published for other writers.
    pub rows: usize,
    /// Finished writers whose leftover objects were deleted and who were forgotten.
    pub forgotten: usize,
}

impl IntakeWorker {
    /// Runs a takeover round every `period` until the node drains.
    pub fn spawn_takeover_loop(
        self: &Arc<Self>,
        ownership: Arc<WorkOwnership>,
        period: Duration,
    ) -> JoinHandle<()> {
        let worker = self.clone();

        tokio::spawn(async move {
            let mut interval = tokio::time::interval(period);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            loop {
                interval.tick().await;

                if worker
                    .drain
                    .as_ref()
                    .is_some_and(|drain| drain.is_draining())
                {
                    return;
                }

                match worker.take_over_lapsed(&ownership).await {
                    Ok(round) if round.streams > 0 || round.fenced > 0 || round.forgotten > 0 => {
                        tracing::info!(
                            fenced = round.fenced,
                            streams = round.streams,
                            rows = round.rows,
                            forgotten = round.forgotten,
                            "WAL takeover round"
                        )
                    }
                    Ok(_) => {}
                    Err(error) => tracing::warn!(%error, "WAL takeover round failed"),
                }
            }
        })
    }

    /// One takeover round.
    #[tracing::instrument(
        name = "worker.wal_takeover",
        parent = None,
        skip_all,
        fields(otel.kind = "internal", molesignal.worker.name = "wal_takeover")
    )]
    pub async fn take_over_lapsed(&self, ownership: &WorkOwnership) -> Result<TakeoverRound> {
        let registry = self.wal.registry().clone();

        let mut round = TakeoverRound {
            fenced: registry.fence_expired().await?,
            ..TakeoverRound::default()
        };

        let lease = self.wal.lease();

        if !lease.is_valid() {
            return Ok(round);
        }

        // Trace candidate logs are no datasets: the trace takeover asks for those.
        let streams = registry
            .orphaned_streams(
                lease.epoch(),
                &OrphanedStreams::Except(durable::candidate_log_type()),
                STREAMS_PER_ROUND,
            )
            .await?;

        let view = ownership.view().await;

        for (writer_epoch, streams) in by_writer(streams) {
            let owned = view.owns(&owner_key(writer_epoch));

            let mine: Vec<WalStreamRow> = streams
                .into_iter()
                .filter(|stream| owned || stream.publisher_epoch == lease.epoch())
                .collect();

            if mine.is_empty() {
                continue;
            }

            match self
                .take_over_writer(writer_epoch, mine, lease.epoch())
                .await
            {
                Ok((streams, rows)) => {
                    round.streams += streams;
                    round.rows += rows;
                }
                Err(error) => tracing::warn!(
                    %writer_epoch,
                    %error,
                    "WAL takeover of a writer failed; it resumes from its checkpoints next round"
                ),
            }
        }

        round.forgotten = self.forget_finished_writers().await?;
        Ok(round)
    }

    /// Claims the streams of one writer and publishes them from its objects, read once. Returns
    /// the streams published and closed, and their rows.
    async fn take_over_writer(
        &self,
        writer_epoch: WriterEpoch,
        streams: Vec<WalStreamRow>,
        claimant: WriterEpoch,
    ) -> Result<(usize, usize)> {
        let mut claimed = Vec::new();

        for stream in streams {
            if self.wal.registry().claim_stream(&stream, claimant).await? {
                claimed.push(stream);
            }
        }

        if claimed.is_empty() {
            return Ok((0, 0));
        }

        let objects = self.list_wal_objects(writer_epoch).await?;

        tracing::info!(
            %writer_epoch,
            writer_node_id = %claimed[0].writer_node_id,
            streams = claimed.len(),
            objects = objects.len(),
            "claimed the WAL of a lapsed writer"
        );

        let outcomes = self.publish_writer(&claimed, claimant, &objects).await?;
        let (mut closed, mut published) = (0, 0);

        for (stream, outcome) in claimed.iter().zip(outcomes) {
            let rows = match outcome {
                Outcome::Published(rows) => rows,
                Outcome::Gone => {
                    tracing::error!(
                        dataset_id = %stream.dataset_id,
                        %writer_epoch,
                        "WAL of a stream or dataset that no longer exists; its records are dropped"
                    );
                    0
                }
                Outcome::Failed(error) => {
                    tracing::warn!(
                        dataset_id = %stream.dataset_id,
                        %writer_epoch,
                        %error,
                        "WAL takeover of a stream failed; it resumes from its checkpoint next round"
                    );
                    continue;
                }
            };

            // The objects stay: other datasets of the writer may still need them. They go with the
            // writer once its last stream is closed.
            self.wal
                .registry()
                .close_stream(
                    &stream.organization_id,
                    &stream.dataset_id,
                    stream.writer_epoch,
                    claimant,
                )
                .await?;

            wal_metrics::inc_takeover_rows(rows);
            closed += 1;
            published += rows;
        }

        Ok((closed, published))
    }

    /// Deletes what is left of the objects of fenced writers with no stream left, then forgets
    /// them. Returns how many were forgotten.
    async fn forget_finished_writers(&self) -> Result<usize> {
        let registry = self.wal.registry().clone();
        let mut forgotten = 0;

        for writer_epoch in registry.finished_writers(FINISHED_PER_ROUND).await? {
            if let Err(error) = self.delete_writer_objects(writer_epoch).await {
                tracing::warn!(
                    %writer_epoch,
                    %error,
                    "deleting the leftover WAL objects of a finished writer failed; retried next round"
                );
                continue;
            }

            if registry.forget_writer(writer_epoch).await? {
                forgotten += 1;
            }
        }

        Ok(forgotten)
    }

    async fn delete_writer_objects(&self, writer_epoch: WriterEpoch) -> Result<()> {
        let mut objects = self.list_wal_objects(writer_epoch).await?;
        objects.extend(self.list(durable::epoch_prefix(writer_epoch.0)).await?);

        let failed = object_wal::delete_objects(self.wal.store(), objects).await;

        if failed.is_empty() {
            Ok(())
        } else {
            Err(Error::unavailable(format!(
                "{} WAL objects could not be deleted",
                failed.len()
            )))
        }
    }

    /// The objects of a writer's dataset WAL, by sequence.
    async fn list_wal_objects(&self, writer_epoch: WriterEpoch) -> Result<Vec<(u64, Path)>> {
        let prefix = Path::from(StorageLayout::wal_writer_prefix(writer_epoch.0));
        let mut objects = self.list(prefix).await?;
        objects.sort_by_key(|(sequence, _)| *sequence);
        Ok(objects)
    }

    async fn list(&self, prefix: Path) -> Result<Vec<(u64, Path)>> {
        let listed: Vec<_> = self
            .wal
            .store()
            .list(Some(&prefix))
            .try_collect()
            .await
            .map_err(|error| Error::unavailable(format!("list WAL objects: {error}")))?;

        Ok(listed
            .into_iter()
            .filter_map(|meta| {
                StorageLayout::wal_object_sequence(meta.location.as_ref())
                    .map(|sequence| (sequence, meta.location))
            })
            .collect())
    }
}

/// The streams grouped by writer, in the order listed (oldest writer first).
fn by_writer(streams: Vec<WalStreamRow>) -> Vec<(WriterEpoch, Vec<WalStreamRow>)> {
    let mut writers: Vec<(WriterEpoch, Vec<WalStreamRow>)> = Vec::new();

    for stream in streams {
        match writers.last_mut() {
            Some((epoch, streams)) if *epoch == stream.writer_epoch => streams.push(stream),
            _ => writers.push((stream.writer_epoch, vec![stream])),
        }
    }

    writers
}

/// The key a writer's WAL is owned by among the intake nodes.
fn owner_key(writer_epoch: WriterEpoch) -> String {
    format!("wal-writer-{}", writer_epoch.0)
}
