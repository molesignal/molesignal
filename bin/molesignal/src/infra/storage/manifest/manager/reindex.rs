// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Active segments indexed before the stream's indexes last changed. A sealed segment is rebuilt
//! with the next generation of its partition's manifest (see [`super::upgrade`]), but a segment
//! is sealed only once it has been written long enough, so a freshly flushed or merged segment
//! would serve its old indexes for days. Such a segment is rebuilt in place instead: its archive
//! and its statistics from its file, swapped in by the catalog in one transaction while the
//! segment is still active. Active segments have no filter object; theirs is built when they are
//! sealed, from the settings of that time.

use domain::{
    storage::{DataSegment, OrganizationScope, PhysicalDataset, ReplaceSegmentIndexes},
    stream::StreamDefinition,
};
use kernel::{Result, time::TimestampMicros};

use super::{PartitionManifestManager, PartitionWork};
use crate::infra::storage::index_rebuild::reindex_segment;

/// Active segments rebuilt for one dataset in one round at most.
const MAX_REINDEXED: usize = 4;

impl PartitionManifestManager {
    /// Rebuilds the active segments of `untouched` partitions indexed before `index_changed_at`,
    /// the newest partitions first and at most [`MAX_REINDEXED`]. Returns how many were rebuilt.
    pub(super) async fn reindex_active(
        &self,
        stream: &StreamDefinition,
        scope: &OrganizationScope,
        dataset: &PhysicalDataset,
        untouched: &[&PartitionWork],
        index_changed_at: Option<i64>,
    ) -> usize {
        let Some(changed_at) = index_changed_at else {
            return 0;
        };

        let mut reindexed = 0;

        for segment in stale_active(untouched, changed_at, MAX_REINDEXED) {
            match self.reindex_in_place(stream, scope, dataset, segment).await {
                Ok(()) => reindexed += 1,
                Err(error) => tracing::warn!(
                    dataset_id = %dataset.id,
                    segment_id = %segment.id,
                    %error,
                    "active segment index rebuild failed; will retry next round"
                ),
            }
        }

        reindexed
    }

    async fn reindex_in_place(
        &self,
        stream: &StreamDefinition,
        scope: &OrganizationScope,
        dataset: &PhysicalDataset,
        segment: &DataSegment,
    ) -> Result<()> {
        let rebuilt = reindex_segment(
            self.object_store.clone(),
            self.object_store.clone(),
            stream,
            &scope.organization_id,
            &dataset.id,
            segment,
            true,
        )
        .await?;

        let archive_key = rebuilt
            .archive
            .as_ref()
            .map(|archive| archive.object.key.clone());

        let not_before = TimestampMicros::now()
            .0
            .saturating_add(self.gc_grace_micros);

        let command = ReplaceSegmentIndexes {
            dataset_id: dataset.id.clone(),
            segment_id: segment.id.clone(),
            column_stats: rebuilt.stats,
            archive: rebuilt.archive,
            gc_not_before_micros: not_before,
        };

        let Err(error) = self.catalog.replace_segment_indexes(scope, command).await else {
            return Ok(());
        };

        // Nothing names the rebuilt archive: compaction, sealing or retention retired the segment
        // first.
        if let Some(key) = archive_key {
            let _ = self.catalog.enqueue_orphan(scope, &key, not_before).await;
        }

        Err(error)
    }
}

/// The active segments of `untouched` indexed before `changed_at` (a segment without the time was
/// indexed before there was one), the newest partitions first and at most `limit`.
fn stale_active<'a>(
    untouched: &[&'a PartitionWork],
    changed_at: i64,
    limit: usize,
) -> Vec<&'a DataSegment> {
    untouched
        .iter()
        .rev()
        .flat_map(|work| work.overlay.iter())
        .filter(|segment| segment.column_stats.indexed_at_micros.unwrap_or(i64::MIN) < changed_at)
        .take(limit)
        .collect()
}

#[cfg(test)]
mod tests {
    use domain::storage::{
        Artifact, ArtifactId, ArtifactRole, ArtifactState, ArtifactTypeId, ColumnStats,
        ObjectChecksum, ObjectKey, Partition, PhysicalDatasetId, SegmentId, SegmentState,
        StoredObject, type_id,
    };
    use kernel::{
        ids::Id,
        time::{TimeRange, TimestampMicros},
    };

    use super::*;

    fn segment(id: &str, indexed_at: Option<i64>) -> DataSegment {
        DataSegment {
            id: SegmentId::from_string(id),
            organization_id: Id::from_string("org"),
            dataset_id: PhysicalDatasetId::from_string("dataset"),
            partition: Partition {
                start_micros: 0,
                end_micros: 3_600_000_000,
                shard: 0,
            },
            time_range: TimeRange::new(TimestampMicros(1), TimestampMicros(2)),
            sequence_range: None,
            row_count: 1,
            schema_fingerprint: None,
            column_stats: ColumnStats {
                indexed_at_micros: indexed_at,
                ..ColumnStats::default()
            },
            flush_id: None,
            output_ordinal: 0,
            primary: Artifact {
                id: ArtifactId::from_string(format!("{id}-data")),
                role: ArtifactRole::PrimaryData,
                artifact_type: ArtifactTypeId::builtin(type_id::builtin::ARTIFACT_PARQUET),
                format_version: 1,
                object: StoredObject {
                    key: ObjectKey::from_string(format!("objects/{id}")),
                    size_bytes: 1,
                    checksum: ObjectChecksum::from_string("b3:test"),
                    etag: None,
                },
                source_artifact_id: None,
                source_checksum: None,
                schema_fingerprint: None,
                state: ArtifactState::Ready,
                failure_reason: None,
            },
            auxiliaries: Vec::new(),
            state: SegmentState::Active,
            visible_from_version: 1,
            retired_at_version: None,
            created_at_micros: 0,
        }
    }

    fn work(overlay: Vec<DataSegment>) -> PartitionWork {
        PartitionWork {
            pointer: None,
            base: vec![segment("sealed", Some(0))],
            overlay,
        }
    }

    fn ids(segments: Vec<&DataSegment>) -> Vec<&str> {
        segments.iter().map(|segment| segment.id.as_str()).collect()
    }

    /// 早于最近一次改索引建索引的活跃段要重建，没记下时刻的也算早；封存的段不在这里重建。新分区先。
    #[test]
    fn active_segments_indexed_before_the_change_are_stale_newest_partition_first() {
        let older = work(vec![segment("old-before", Some(10))]);

        let newer = work(vec![
            segment("before", Some(10)),
            segment("after", Some(30)),
            segment("unknown", None),
            segment("at", Some(20)),
        ]);

        let untouched = [&older, &newer];

        assert_eq!(
            ids(stale_active(&untouched, 20, 10)),
            vec!["before", "unknown", "old-before"]
        );
        assert_eq!(
            ids(stale_active(&untouched, 20, 2)),
            vec!["before", "unknown"]
        );
        assert_eq!(ids(stale_active(&untouched, 5, 10)), vec!["unknown"]);
    }
}
