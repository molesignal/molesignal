// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Sweeps that merge the small files of a stream: a full one over its whole retention, and one
//! over its recent partitions that skips each dataset left with nothing to merge since it last
//! changed, cheap enough to run soon after every write.

use std::{collections::HashMap, sync::Mutex};

use domain::{
    storage::{DataSegment, PhysicalDataset, PhysicalDatasetId},
    stream::{StreamDefinition, StreamSettings, StreamType, TextCompression},
};
use kernel::{
    Result,
    time::{TimeRange, TimestampMicros},
};

use super::{
    Compactor, build_groups, daily_groups, failures, merged, partition::waiting, valid_primary,
    validate_day, validate_group,
};

/// How far back a sweep of the changed datasets looks, by partition time: far enough for rows
/// written a day late, such as a backfill of the last day. Older partitions wait for a full sweep.
const RECENT_MICROS: i64 = 2 * 24 * 60 * 60 * 1_000_000;

/// The catalog version of each dataset at which a sweep left it with nothing to merge and no
/// partition that would become worth merging by itself as time passes.
#[derive(Default)]
pub(super) struct SettledVersions(Mutex<HashMap<PhysicalDatasetId, u64>>);

impl SettledVersions {
    fn is_settled(&self, dataset: &PhysicalDataset) -> bool {
        self.lock().get(&dataset.id) == Some(&dataset.catalog_version)
    }

    fn record(&self, dataset: &PhysicalDataset, settled: bool) {
        let mut versions = self.lock();

        if settled {
            versions.insert(dataset.id.clone(), dataset.catalog_version);
        } else {
            versions.remove(&dataset.id);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<PhysicalDatasetId, u64>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Compactor {
    #[tracing::instrument(
        name = "worker.compactor",
        parent = None,
        skip_all,
        fields(
            otel.kind = "internal",
            molesignal.worker.name = "compactor",
            molesignal.stream.type = ?stream.stream_type
        )
    )]
    /// Merges the small files of `stream` in `time_range`, each small finished day into one file
    /// as well where its `settings` say so, and writes the merged files as they say.
    pub async fn sweep_one(
        &self,
        stream: &StreamDefinition,
        time_range: TimeRange,
        settings: &StreamSettings,
    ) -> Result<usize> {
        let datasets = self.datasets_for_stream(stream).await?;
        let mut total = 0;

        for dataset in &datasets {
            total += self
                .sweep_dataset(
                    stream,
                    dataset,
                    time_range,
                    settings.daily_merge,
                    settings.text_compression,
                )
                .await?;
        }

        Ok(total)
    }

    #[tracing::instrument(
        name = "worker.compactor.changed",
        parent = None,
        skip_all,
        fields(
            otel.kind = "internal",
            molesignal.worker.name = "compactor",
            molesignal.stream.type = ?stream.stream_type
        )
    )]
    /// Merges the small files of the recent partitions of `stream`, in the datasets that changed
    /// since a sweep left them with nothing to merge, writing the merged files as its `settings`
    /// say. Days are merged by [`Self::sweep_one`] only.
    pub async fn sweep_changed(
        &self,
        stream: &StreamDefinition,
        settings: &StreamSettings,
    ) -> Result<usize> {
        let now = TimestampMicros::now();
        let recent = TimeRange::new(TimestampMicros(now.0.saturating_sub(RECENT_MICROS)), now);
        let datasets = self.datasets_for_stream(stream).await?;
        let mut total = 0;

        for dataset in &datasets {
            if !self.settled.is_settled(dataset) {
                total += self
                    .sweep_dataset(stream, dataset, recent, false, settings.text_compression)
                    .await?;
            }
        }

        Ok(total)
    }

    async fn sweep_dataset(
        &self,
        stream: &StreamDefinition,
        dataset: &PhysicalDataset,
        time_range: TimeRange,
        daily_merge: bool,
        text: TextCompression,
    ) -> Result<usize> {
        let target_bytes = self.settings.target_bytes();
        let segments = self.snapshot_dataset(stream, dataset, time_range).await?;

        let merges_days =
            daily_merge && matches!(stream.stream_type, StreamType::LOGS | StreamType::TRACES);

        let days = merges_days.then(|| segments.clone());
        let mut candidates = Vec::new();

        for segment in segments {
            if valid_primary(&segment) && segment.primary.object.size_bytes < target_bytes {
                candidates.push(segment);
            } else if !valid_primary(&segment) {
                failures()
                    .with_label_values(&["invalid_primary_artifact"])
                    .inc();

                tracing::error!(
                    dataset_id = %dataset.id,
                    segment_id = %segment.id,
                    "compactor skipped active segment without a supported ready Parquet primary Artifact"
                );
            }
        }

        let now = TimestampMicros::now().0;
        let waiting = waiting(&candidates, now);
        let (groups, invalid) = build_groups(candidates, target_bytes, now);

        for segment in invalid {
            failures().with_label_values(&["invalid_partition"]).inc();
            tracing::error!(
                dataset_id = %dataset.id,
                segment_id = %segment.id,
                start = segment.time_range.start.0,
                end = segment.time_range.end.0,
                "compactor refused segment outside its Catalog partition"
            );
        }

        // A merge changes the catalog version, so the next sweep of the changed datasets looks
        // again; a failed one is retried by it.
        self.settled.record(dataset, groups.is_empty() && !waiting);

        let mut merged_groups = 0;
        let hours_changed = !groups.is_empty();

        for group in groups {
            let merging = validate_group(&group, &dataset.id);

            let outcome = match merging {
                Ok(partition) => {
                    self.merge_into(stream, dataset, &group, partition, text)
                        .await
                }
                Err(error) => Err(error),
            };

            merged_groups += self.count_merge(stream, dataset, group.len(), outcome);
        }

        if let Some(segments) = days {
            // Merging the hours replaced or tombstoned some of the segments read above.
            let segments = if hours_changed {
                self.snapshot_dataset(stream, dataset, time_range).await?
            } else {
                segments
            };

            merged_groups += self.merge_days(stream, dataset, segments, text).await;
        }

        Ok(merged_groups)
    }

    /// Merges each small finished day of `segments` into one Segment, after the hours are merged.
    async fn merge_days(
        &self,
        stream: &StreamDefinition,
        dataset: &PhysicalDataset,
        segments: Vec<DataSegment>,
        text: TextCompression,
    ) -> usize {
        let segments = segments.into_iter().filter(valid_primary);
        let days = daily_groups(
            segments,
            self.settings.target_bytes(),
            TimestampMicros::now().0,
        );
        let mut merged_days = 0;

        for (day, group) in days {
            let outcome = match validate_day(&group, &dataset.id, day) {
                Ok(()) => self.merge_into(stream, dataset, &group, day, text).await,
                Err(error) => Err(error),
            };

            merged_days += self.count_merge(stream, dataset, group.len(), outcome);
        }

        merged_days
    }

    /// 1 when a merge happened; a failed merge is logged and retried by the next sweep.
    fn count_merge(
        &self,
        stream: &StreamDefinition,
        dataset: &PhysicalDataset,
        group_size: usize,
        outcome: Result<bool>,
    ) -> usize {
        match outcome {
            Ok(true) => {
                merged().inc();
                1
            }
            Ok(false) => 0,
            Err(error) => {
                tracing::warn!(
                    stream = %stream.name,
                    dataset_id = %dataset.id,
                    group_size,
                    %error,
                    "compactor merge group failed; will retry next sweep"
                );
                0
            }
        }
    }
}
