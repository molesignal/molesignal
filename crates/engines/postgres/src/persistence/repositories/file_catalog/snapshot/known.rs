// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Dataset files read earlier, kept for as long as the dataset stays at the version they were read
//! at. They are never answered from without that version read anew from the database, so a change
//! committed by any node shows in the next snapshot.

use std::{collections::HashMap, sync::Arc, time::Duration};

use domain::storage::OrganizationScope;
use kernel::time::TimeRange;
use moka::sync::Cache;

use super::{Files, Head};

/// Most segments of one selection read whole. A dataset with more is read by time range alone.
pub(super) const MAX_KNOWN_SEGMENTS: usize = 4096;
/// Segments and manifests kept over all datasets, each a few kilobytes with its statistics.
const MAX_KEPT: u64 = 20_000;
/// A dataset no query asks for goes after this long.
const IDLE: Duration = Duration::from_secs(600);

/// A dataset's files at one version: those that meet a time range, or all of them.
pub(super) struct KnownDataset {
    version: u64,
    range: Option<TimeRange>,
    files: Files,
}

impl KnownDataset {
    /// `range` is what the files were read by, `None` when they are all the dataset has.
    pub(super) fn new(version: u64, range: Option<TimeRange>, files: Files) -> Self {
        Self {
            version,
            range,
            files,
        }
    }

    /// Every file that meets `range` is among these.
    fn covers(&self, range: TimeRange) -> bool {
        self.range
            .is_none_or(|known| known.start <= range.start && range.end <= known.end)
    }

    /// The files that meet `range`, both of its ends included, as the catalog's statements choose
    /// them.
    pub(super) fn select(&self, range: TimeRange) -> Files {
        Files {
            segments: self
                .files
                .segments
                .iter()
                .filter(|segment| segment.time_range.overlaps(range))
                .cloned()
                .collect(),
            manifests: self
                .files
                .manifests
                .iter()
                .filter(|manifest| {
                    manifest.partition.start_micros <= range.end.0
                        && manifest.partition.end_micros >= range.start.0
                })
                .cloned()
                .collect(),
        }
    }
}

/// The datasets read lately, by organization and dataset.
pub(in super::super) struct KnownDatasets {
    datasets: Cache<(String, String), Arc<KnownDataset>>,
}

impl KnownDatasets {
    pub(in super::super) fn new() -> Self {
        let datasets = Cache::builder()
            .max_capacity(MAX_KEPT)
            .weigher(|_, dataset: &Arc<KnownDataset>| {
                let files = dataset.files.segments.len() + dataset.files.manifests.len();
                u32::try_from(files + 1).unwrap_or(u32::MAX)
            })
            .time_to_idle(IDLE)
            .build();

        Self { datasets }
    }

    /// Every dataset of `ids` whose files that meet `range` are known at the version its head
    /// says; `None` when one of them is not.
    pub(super) fn find(
        &self,
        scope: &OrganizationScope,
        ids: &[String],
        heads: &HashMap<String, Head>,
        range: TimeRange,
    ) -> Option<HashMap<String, Arc<KnownDataset>>> {
        ids.iter()
            .map(|id| {
                let known = self.at_version(scope, id, heads)?;
                known.covers(range).then(|| (id.clone(), known))
            })
            .collect()
    }

    /// Some dataset of `ids` has files known at its present version.
    pub(super) fn any_at_version(
        &self,
        scope: &OrganizationScope,
        ids: &[String],
        heads: &HashMap<String, Head>,
    ) -> bool {
        ids.iter()
            .any(|id| self.at_version(scope, id, heads).is_some())
    }

    pub(super) fn keep(&self, scope: &OrganizationScope, id: &str, dataset: Arc<KnownDataset>) {
        self.datasets.insert(key(scope, id), dataset);
    }

    fn at_version(
        &self,
        scope: &OrganizationScope,
        id: &str,
        heads: &HashMap<String, Head>,
    ) -> Option<Arc<KnownDataset>> {
        let known = self.datasets.get(&key(scope, id))?;
        (heads.get(id)?.version == known.version).then_some(known)
    }
}

fn key(scope: &OrganizationScope, id: &str) -> (String, String) {
    (scope.organization_id.as_str().to_owned(), id.to_owned())
}

#[cfg(test)]
mod tests {
    use domain::storage::{
        ObjectChecksum, ObjectKey, Partition, PartitionManifestPointer, PhysicalDatasetId,
        StoredObject,
    };
    use kernel::{ids::Id, time::TimestampMicros};

    use super::*;

    fn range(start: i64, end: i64) -> TimeRange {
        TimeRange::new(TimestampMicros(start), TimestampMicros(end))
    }

    fn scope(name: &str) -> OrganizationScope {
        OrganizationScope::new(Id::from_string(name))
    }

    /// Manifests of the partitions `[start, start + 10)`.
    fn files(starts: &[i64]) -> Files {
        let manifests = starts
            .iter()
            .map(|&start| PartitionManifestPointer {
                organization_id: Id::from_string("org"),
                dataset_id: PhysicalDatasetId::from_string("d".to_owned()),
                partition: Partition {
                    start_micros: start,
                    end_micros: start + 10,
                    shard: 0,
                },
                generation: 1,
                object: StoredObject {
                    key: ObjectKey::from_string(format!("m{start}")),
                    size_bytes: 1,
                    checksum: ObjectChecksum::from_string("c".to_owned()),
                    etag: None,
                },
                segment_count: 1,
                created_at_micros: 0,
            })
            .collect();

        Files {
            segments: Vec::new(),
            manifests,
        }
    }

    fn heads(version: u64) -> HashMap<String, Head> {
        HashMap::from([(
            "d".to_owned(),
            Head {
                version,
                checkpoints: Vec::new(),
            },
        )])
    }

    fn starts(files: &Files) -> Vec<i64> {
        files
            .manifests
            .iter()
            .map(|manifest| manifest.partition.start_micros)
            .collect()
    }

    #[test]
    fn files_are_known_at_their_version_and_inside_their_range_only() {
        let known = KnownDatasets::new();
        let ids = ["d".to_owned()];
        let org = scope("org");
        let dataset = KnownDataset::new(7, Some(range(0, 100)), files(&[0, 50]));
        known.keep(&org, "d", Arc::new(dataset));

        assert!(known.find(&org, &ids, &heads(7), range(0, 100)).is_some());
        assert!(known.find(&org, &ids, &heads(7), range(20, 30)).is_some());
        assert!(known.find(&org, &ids, &heads(7), range(20, 101)).is_none());
        assert!(known.find(&org, &ids, &heads(8), range(20, 30)).is_none());

        let other = scope("other");
        assert!(known.find(&other, &ids, &heads(7), range(0, 1)).is_none());

        assert!(known.any_at_version(&org, &ids, &heads(7)));
        assert!(!known.any_at_version(&org, &ids, &heads(8)));
    }

    #[test]
    fn a_dataset_known_whole_answers_any_range_with_the_files_that_meet_it() {
        let dataset = KnownDataset::new(1, None, files(&[0, 10, 50]));

        assert!(dataset.covers(range(i64::MIN, i64::MAX)));
        assert_eq!(starts(&dataset.select(range(0, 100))), [0, 10, 50]);
        // Both ends count, as in the statements: the partition 0 ends where the range starts.
        assert_eq!(starts(&dataset.select(range(10, 20))), [0, 10]);
        assert_eq!(starts(&dataset.select(range(61, 90))), Vec::<i64>::new());
    }
}
