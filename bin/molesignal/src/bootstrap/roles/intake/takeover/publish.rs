// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Publishing the claimed streams of one writer from its objects.
//!
//! The writer's objects are read once, in sequence order, and each section goes to the claimed
//! stream of its dataset; sections of datasets claimed by no one here are skipped. What the
//! streams hold is published once it passes `takeover_byte_cap` in all, always where an object
//! ends, so a segment's sequence range holds whole objects. A stream whose records cannot be
//! published is left for the next round, and the others go on.

use std::collections::HashMap;

use domain::{
    storage::{
        OrganizationScope, PhysicalDataset, PhysicalDatasetId, WalSequence, WalStreamRow,
        WriterEpoch,
    },
    stream::StreamDefinition,
};
use kernel::{Error, Result};
use object_store::{ObjectStoreExt, path::Path};

use super::super::{IntakeWorker, flush::PublishError};
use crate::infra::intake::{BufferWriter, RecordBuilder, object_wal, physical_schema, wal_record};

/// What became of one claimed stream.
pub(super) enum Outcome {
    Published(usize),
    /// The stream or its dataset no longer exists: the records have nowhere to go.
    Gone,
    /// Left for the next round, which resumes from the stream's checkpoint.
    Failed(Error),
}

/// Where a takeover publishes: the stream and dataset the records belong to, and the rows read.
struct Target {
    stream: StreamDefinition,
    dataset: PhysicalDataset,
    builder: RecordBuilder,
}

/// One claimed stream while the writer's objects are read.
struct Claim<'a> {
    row: &'a WalStreamRow,
    /// The last sequence its committed flushes cover.
    committed: u64,
    target: Option<Target>,
    pending_bytes: usize,
    rows: usize,
    /// `None` while records still go in.
    end: Option<Outcome>,
}

impl Claim<'_> {
    fn wants(&self, sequence: u64) -> bool {
        self.end.is_none() && sequence > self.committed
    }
}

impl IntakeWorker {
    /// Publishes every record past each stream's checkpoint; returns an outcome per stream, in
    /// the order given. An object that cannot be read fails the whole writer for this round.
    pub(super) async fn publish_writer(
        &self,
        streams: &[WalStreamRow],
        publisher: WriterEpoch,
        objects: &[(u64, Path)],
    ) -> Result<Vec<Outcome>> {
        let mut claims: HashMap<PhysicalDatasetId, Claim<'_>> = HashMap::new();

        for row in streams {
            let claim = Claim {
                row,
                committed: self.committed_sequence(row).await?,
                target: None,
                pending_bytes: 0,
                rows: 0,
                end: None,
            };

            claims.insert(row.dataset_id.clone(), claim);
        }

        for (sequence, path) in objects {
            if !claims.values().any(|claim| claim.wants(*sequence)) {
                continue;
            }

            let sections = self.read_sections(path).await?;

            for section in sections {
                let Some(claim) = claims.get_mut(&section.dataset_id) else {
                    continue;
                };

                if !claim.wants(*sequence) {
                    continue;
                }

                if let Err(error) = self
                    .take_records(claim, &section.records, *sequence, path)
                    .await
                {
                    claim.end = Some(Outcome::Failed(error));
                }
            }

            let pending: usize = claims.values().map(|claim| claim.pending_bytes).sum();

            if pending >= self.takeover_byte_cap {
                for claim in claims.values_mut() {
                    self.publish_claim(claim, publisher).await;
                }
            }
        }

        let mut outcomes = Vec::with_capacity(streams.len());

        for row in streams {
            let Some(mut claim) = claims.remove(&row.dataset_id) else {
                outcomes.push(Outcome::Failed(Error::internal("claim lost")));
                continue;
            };

            self.publish_claim(&mut claim, publisher).await;
            outcomes.push(claim.end.unwrap_or(Outcome::Published(claim.rows)));
        }

        Ok(outcomes)
    }

    /// The last sequence of the stream's writer that committed flushes of its dataset cover.
    async fn committed_sequence(&self, row: &WalStreamRow) -> Result<u64> {
        let scope = OrganizationScope::new(row.organization_id.clone());

        Ok(self
            .file_catalog
            .wal_checkpoints(&scope, &row.dataset_id)
            .await?
            .into_iter()
            .find(|checkpoint| {
                checkpoint.writer_node_id == row.writer_node_id
                    && checkpoint.writer_epoch == row.writer_epoch
            })
            .map_or(0, |checkpoint| checkpoint.committed_sequence.0))
    }

    async fn read_sections(&self, path: &Path) -> Result<Vec<object_wal::Section>> {
        let bytes = self
            .wal
            .store()
            .get(path)
            .await
            .map_err(|error| Error::unavailable(format!("read WAL object {path}: {error}")))?
            .bytes()
            .await
            .map_err(|error| Error::unavailable(format!("read WAL object {path}: {error}")))?;

        object_wal::decode_sections(&bytes, self.wal.cipher())
            .map_err(|error| Error::internal(format!("WAL object {path}: {error}")))
    }

    /// Adds one object's records of a stream to what it holds.
    async fn take_records(
        &self,
        claim: &mut Claim<'_>,
        records: &[Vec<u8>],
        sequence: u64,
        path: &Path,
    ) -> Result<()> {
        let writer = BufferWriter::new(claim.row.writer_node_id.clone(), claim.row.writer_epoch);

        for record in records {
            let batch = wal_record::decode(record)
                .map_err(|error| Error::internal(format!("WAL record in {path}: {error}")))?;

            if batch.columns.num_rows() == 0 {
                continue;
            }

            if batch.org_id != claim.row.organization_id {
                return Err(Error::conflict(format!(
                    "WAL object {path} holds a record of dataset {} from another organization",
                    claim.row.dataset_id
                )));
            }

            if claim.target.is_none() {
                match self.takeover_target(claim.row, &batch).await? {
                    Some(found) => claim.target = Some(found),
                    None => {
                        claim.end = Some(Outcome::Gone);
                        return Ok(());
                    }
                }
            }

            let target = claim.target.as_mut().expect("target set above");
            target.builder.add_accounted_bytes(record.len());
            target.builder.add_collected_bytes(batch.collected_bytes);
            target
                .builder
                .push_batch(&batch.columns, &writer, WalSequence(sequence))
                .map_err(|error| Error::internal(format!("takeover push: {error}")))?;

            claim.rows += batch.columns.num_rows();
            claim.pending_bytes += record.len();
        }

        Ok(())
    }

    /// Publishes what a stream holds, if it still takes records.
    async fn publish_claim(&self, claim: &mut Claim<'_>, publisher: WriterEpoch) {
        if claim.end.is_some() || claim.pending_bytes == 0 {
            return;
        }

        let Some(target) = claim.target.as_mut() else {
            return;
        };

        match self.publish_takeover(target, publisher).await {
            Ok(true) => claim.pending_bytes = 0,
            Ok(false) => claim.end = Some(Outcome::Gone),
            Err(error) => claim.end = Some(Outcome::Failed(error)),
        }
    }

    /// The stream and dataset of the records, or `None` when they are gone: the stream was
    /// deleted, or deleted and made again (its dataset is then another one).
    async fn takeover_target(
        &self,
        stream: &WalStreamRow,
        batch: &wal_record::WalBatch,
    ) -> Result<Option<Target>> {
        let definition = match self
            .streams
            .get(&batch.org_id, &batch.stream, batch.stream_type)
            .await
        {
            Ok(definition) => definition,
            Err(Error::NotFound(_)) => return Ok(None),
            Err(error) => return Err(error),
        };

        let resolved = self
            .datasets
            .resolve(&definition, stream.dataset_type.clone())
            .await?;

        if resolved.dataset.id != stream.dataset_id {
            return Ok(None);
        }

        let builder =
            RecordBuilder::new(&physical_schema::project(&definition, &stream.dataset_type));

        Ok(Some(Target {
            stream: definition,
            dataset: resolved.dataset.clone(),
            builder,
        }))
    }

    /// Publishes what the target holds; `false` when its dataset is gone from the catalog.
    async fn publish_takeover(&self, target: &mut Target, publisher: WriterEpoch) -> Result<bool> {
        let Some(generation) = target
            .builder
            .begin_flush()
            .map_err(|error| Error::internal(format!("takeover rotation: {error}")))?
        else {
            return Ok(true);
        };

        match self
            .publish_generation(&target.stream, &target.dataset, &generation, publisher)
            .await
        {
            Ok(_) => {
                target
                    .builder
                    .complete_flush(&generation.flush_id())
                    .map_err(|error| Error::internal(format!("takeover retirement: {error}")))?;

                Ok(true)
            }
            Err(PublishError::Commit(Error::NotFound(_))) => Ok(false),
            Err(PublishError::Write(error) | PublishError::Commit(error)) => Err(error),
        }
    }
}
