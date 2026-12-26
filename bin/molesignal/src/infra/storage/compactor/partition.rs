// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Partition-local greedy compaction grouping. Only segments written with the same field partition
//! (or none) are merged: the merged segment records that partition for every one of its rows. The
//! same holds for the clustering of their rows: a merge keeps the order its inputs share.

use std::collections::{BTreeMap, HashMap};

use domain::{
    storage::{DataSegment, Partition, PhysicalDatasetId},
    stream::{Clustering, FieldPartitions},
};
use kernel::{Error, Result};

type PartitionKey = (i64, i64, u16, FieldPartitions, Clustering);

/// Most inputs one merge reads. A merge holds a window of every input at once (see
/// [`input_window_bytes`]); the segments past this many are merged with the result in a later
/// round, which writes the rows of the first round again.
const MAX_GROUP_SEGMENTS: usize = 128;

/// Compressed bytes a merge reads at once, shared by its inputs.
const INPUT_WINDOWS_BYTES: u64 = 256 * 1024 * 1024;

/// Most compressed bytes of one input read at a time.
const MAX_INPUT_WINDOW_BYTES: u64 = 4 * 1024 * 1024;

/// Compressed bytes of each input read at a time by a merge of `inputs` segments: their share of
/// [`INPUT_WINDOWS_BYTES`], at most [`MAX_INPUT_WINDOW_BYTES`]. A merge of many small flushed
/// files holds no more than one of a few large ones, so an hour's files are merged in one round.
pub(super) fn input_window_bytes(inputs: usize) -> u64 {
    (INPUT_WINDOWS_BYTES / inputs.max(1) as u64).min(MAX_INPUT_WINDOW_BYTES)
}

const DAY_MICROS: i64 = 24 * 60 * 60 * 1_000_000;

/// How long after a day ends its segments are merged: late rows of the last hours have arrived.
const DAY_SETTLE_MICROS: i64 = 60 * 60 * 1_000_000;

/// How long a partition whose hour is over goes without a new file before it counts as written:
/// longer than an intake flush interval, shorter than a compactor tick, so a merge output of the
/// last tick does not hold it back.
const WRITTEN_AFTER_MICROS: i64 = 2 * 60 * 1_000_000;

/// Groups the segments of each partition into merges of at most `target_bytes`, the newest
/// partition first: recent data is what most queries read. A partition still being written at
/// `now` keeps each segment that outweighs the smaller ones of its group out of the merge (see
/// [`worth_merging`]); a written one is merged whole, so its hour ends as one file instead of a
/// large and a small one that overlap and make a query read them together.
pub(super) fn build_groups(
    segments: impl IntoIterator<Item = DataSegment>,
    target_bytes: u64,
    now: i64,
) -> (Vec<Vec<DataSegment>>, Vec<DataSegment>) {
    let mut partitions: BTreeMap<PartitionKey, Vec<DataSegment>> = BTreeMap::new();
    let mut invalid = Vec::new();

    for segment in segments {
        if !time_range_within_partition(&segment) {
            invalid.push(segment);
            continue;
        }

        let partition = segment.partition;

        partitions
            .entry((
                partition.start_micros,
                partition.end_micros,
                partition.shard,
                segment.column_stats.partitions.clone(),
                segment.column_stats.clustering.clone(),
            ))
            .or_default()
            .push(segment);
    }

    let mut groups = Vec::new();

    for segments in partitions.values_mut().rev() {
        segments.sort_by(|left, right| {
            left.time_range
                .start
                .cmp(&right.time_range.start)
                .then_with(|| left.id.as_str().cmp(right.id.as_str()))
        });

        let written = written(segments.iter(), now);
        let mut current = Vec::new();
        let mut size = 0_u64;

        for segment in segments.drain(..) {
            let segment_size = segment.primary.object.size_bytes;

            let full = current.len() >= MAX_GROUP_SEGMENTS
                || size.saturating_add(segment_size) > target_bytes;

            if !current.is_empty() && full {
                groups.extend(worth_merging(std::mem::take(&mut current), written));
                size = 0;
            }

            size = size.saturating_add(segment_size);
            current.push(segment);
        }

        groups.extend(worth_merging(current, written));
    }

    (groups, invalid)
}

/// Whether the partition of `segments` is written at `now`: its hour is over and no file has
/// been added to it for [`WRITTEN_AFTER_MICROS`].
fn written<'a>(segments: impl IntoIterator<Item = &'a DataSegment>, now: i64) -> bool {
    let quiet_since = now.saturating_sub(WRITTEN_AFTER_MICROS);

    segments.into_iter().all(|segment| {
        segment.partition.end_micros <= now && segment.created_at_micros <= quiet_since
    })
}

/// Whether a partition of `segments` holds two or more of them and is not yet written at `now`:
/// a later sweep may merge it whole although no file comes.
pub(super) fn waiting(segments: &[DataSegment], now: i64) -> bool {
    let mut partitions: HashMap<Partition, Vec<&DataSegment>> = HashMap::new();

    for segment in segments {
        partitions
            .entry(segment.partition)
            .or_default()
            .push(segment);
    }

    partitions
        .into_values()
        .any(|segments| segments.len() >= 2 && !written(segments, now))
}

/// The part of `group` worth merging: all of it, unless its partition is still being written.
/// Then each segment that outweighs the smaller ones together stays out, from the largest down:
/// merging it would write it again to add a little to it, at every sweep while its partition
/// fills. So the smaller ones are merged on their own, and a row is written again only when its
/// segment at least doubles, however often the partition is swept. Once the partition is
/// `written` the large segments are written once more with the rest. `None` when fewer than two
/// segments are left.
fn worth_merging(mut group: Vec<DataSegment>, written: bool) -> Option<Vec<DataSegment>> {
    if !written {
        let size = |segment: &DataSegment| segment.primary.object.size_bytes;

        group.sort_by_key(|segment| std::cmp::Reverse(size(segment)));

        let mut rest = group.iter().map(size).fold(0_u64, u64::saturating_add);
        let mut kept_out = 0;

        for segment in &group {
            rest = rest.saturating_sub(size(segment));

            if size(segment) <= rest {
                break;
            }

            kept_out += 1;
        }

        group.drain(..kept_out);

        // Back to the order of the group, by time.
        group.sort_by(|left, right| {
            left.time_range
                .start
                .cmp(&right.time_range.start)
                .then_with(|| left.id.as_str().cmp(right.id.as_str()))
        });
    }

    (group.len() >= 2).then_some(group)
}

pub(super) fn validate_group(
    group: &[DataSegment],
    dataset_id: &PhysicalDatasetId,
) -> Result<Partition> {
    let first = group
        .first()
        .ok_or_else(|| Error::invalid("compactor group is empty"))?;

    for segment in group {
        if segment.dataset_id != *dataset_id
            || segment.organization_id != first.organization_id
            || segment.partition != first.partition
            || segment.column_stats.partitions != first.column_stats.partitions
            || segment.column_stats.clustering != first.column_stats.clustering
            || !time_range_within_partition(segment)
        {
            return Err(Error::invalid(
                "compactor refuses a group spanning dataset, organization, partition, field \
                 partition or clustering",
            ));
        }
    }

    Ok(first.partition)
}

/// The partition fields every segment of `group` was written with; none unless they share them.
pub(super) fn common_partitions(group: &[DataSegment]) -> FieldPartitions {
    let Some(first) = group.first() else {
        return FieldPartitions::default();
    };

    let partitions = &first.column_stats.partitions;

    if group
        .iter()
        .all(|segment| segment.column_stats.partitions == *partitions)
    {
        partitions.clone()
    } else {
        FieldPartitions::default()
    }
}

/// The clustering every segment of `group` was written in; none unless they share it.
pub(super) fn common_clustering(group: &[DataSegment]) -> Clustering {
    let Some(first) = group.first() else {
        return Clustering::default();
    };

    let clustering = &first.column_stats.clustering;

    if group
        .iter()
        .all(|segment| segment.column_stats.clustering == *clustering)
    {
        clustering.clone()
    } else {
        Clustering::default()
    }
}

/// The days to merge into one segment each, with the segments of each: a day that ended at least
/// [`DAY_SETTLE_MICROS`] before `now`, whose segments lie in more than one partition inside it
/// and together fit in `target_bytes`. A stream that writes little then keeps one file a day
/// instead of one an hour, so a query over weeks opens a few dozen files instead of hundreds.
pub(super) fn daily_groups(
    segments: impl IntoIterator<Item = DataSegment>,
    target_bytes: u64,
    now: i64,
) -> Vec<(Partition, Vec<DataSegment>)> {
    let mut days: BTreeMap<(i64, u16, FieldPartitions, Clustering), Vec<DataSegment>> =
        BTreeMap::new();

    for segment in segments {
        let day = segment.partition.start_micros.div_euclid(DAY_MICROS) * DAY_MICROS;

        let inside = time_range_within_partition(&segment)
            && segment.partition.end_micros <= day.saturating_add(DAY_MICROS)
            && day.saturating_add(DAY_MICROS) <= now.saturating_sub(DAY_SETTLE_MICROS);

        if inside {
            days.entry((
                day,
                segment.partition.shard,
                segment.column_stats.partitions.clone(),
                segment.column_stats.clustering.clone(),
            ))
            .or_default()
            .push(segment);
        }
    }

    days.into_iter()
        .filter_map(|((day, shard, _, _), mut segments)| {
            let partitions = segments
                .iter()
                .map(|segment| segment.partition)
                .collect::<std::collections::HashSet<_>>();

            let size = segments
                .iter()
                .map(|segment| segment.primary.object.size_bytes)
                .fold(0_u64, u64::saturating_add);

            if segments.len() < 2 || partitions.len() < 2 || size > target_bytes {
                return None;
            }

            segments.sort_by(|left, right| {
                left.time_range
                    .start
                    .cmp(&right.time_range.start)
                    .then_with(|| left.id.as_str().cmp(right.id.as_str()))
            });

            segments.truncate(MAX_GROUP_SEGMENTS);

            let partition = Partition {
                start_micros: day,
                end_micros: day + DAY_MICROS,
                shard,
            };

            Some((partition, segments))
        })
        .collect()
}

/// Every segment of `group` belongs to `dataset_id` and one organization and lies inside `day`,
/// in the same shard.
pub(super) fn validate_day(
    group: &[DataSegment],
    dataset_id: &PhysicalDatasetId,
    day: Partition,
) -> Result<()> {
    let first = group
        .first()
        .ok_or_else(|| Error::invalid("compactor group is empty"))?;

    let fits = group.iter().all(|segment| {
        segment.dataset_id == *dataset_id
            && segment.organization_id == first.organization_id
            && segment.partition.shard == day.shard
            && segment.column_stats.partitions == first.column_stats.partitions
            && segment.column_stats.clustering == first.column_stats.clustering
            && day.start_micros <= segment.partition.start_micros
            && segment.partition.end_micros <= day.end_micros
            && time_range_within_partition(segment)
    });

    if !fits {
        return Err(Error::invalid(
            "compactor refuses a daily group spanning dataset, organization, shard or day",
        ));
    }

    Ok(())
}

fn time_range_within_partition(segment: &DataSegment) -> bool {
    segment.partition.start_micros <= segment.time_range.start.0
        && segment.time_range.end.0 < segment.partition.end_micros
        && segment.time_range.start.0 <= segment.time_range.end.0
}

#[cfg(test)]
mod tests {
    use domain::{
        storage::{
            Artifact, ArtifactId, ArtifactRole, ArtifactState, ArtifactTypeId, ColumnStats,
            ObjectChecksum, ObjectKey, SchemaFingerprint, SegmentId, SegmentState, StoredObject,
            type_id,
        },
        stream::{FieldPartition, PartitionScheme},
    };
    use kernel::{
        ids::Id,
        time::{TimeRange, TimestampMicros},
    };

    use super::*;

    fn segment(
        id: &str,
        dataset: &PhysicalDatasetId,
        partition_start: i64,
        size: u64,
    ) -> DataSegment {
        let partition = Partition {
            start_micros: partition_start,
            end_micros: partition_start + 3_600_000_000,
            shard: 0,
        };
        DataSegment {
            id: SegmentId::from_string(id),
            organization_id: Id::from_string("org"),
            dataset_id: dataset.clone(),
            partition,
            time_range: TimeRange::new(
                TimestampMicros(partition_start + 1),
                TimestampMicros(partition_start + 2),
            ),
            sequence_range: None,
            row_count: 1,
            schema_fingerprint: Some(SchemaFingerprint(1)),
            column_stats: ColumnStats::default(),
            flush_id: None,
            output_ordinal: 0,
            primary: Artifact {
                id: ArtifactId::generate(),
                role: ArtifactRole::PrimaryData,
                artifact_type: ArtifactTypeId::builtin(type_id::builtin::ARTIFACT_PARQUET),
                format_version: 1,
                object: StoredObject {
                    key: ObjectKey::from_string(format!("objects/{id}")),
                    size_bytes: size,
                    checksum: ObjectChecksum::from_string("b3:test"),
                    etag: None,
                },
                source_artifact_id: None,
                source_checksum: None,
                schema_fingerprint: Some(SchemaFingerprint(1)),
                state: ArtifactState::Ready,
                failure_reason: None,
                sections: Vec::new(),
            },
            auxiliaries: Vec::new(),
            state: SegmentState::Active,
            visible_from_version: 1,
            retired_at_version: None,
            created_at_micros: 0,
        }
    }

    #[test]
    fn never_groups_across_catalog_partitions() {
        let dataset = PhysicalDatasetId::from_string("dataset");
        let segments = vec![
            segment("a", &dataset, 0, 10),
            segment("b", &dataset, 0, 10),
            segment("c", &dataset, 3_600_000_000, 10),
            segment("d", &dataset, 3_600_000_000, 10),
        ];
        let (groups, invalid) = build_groups(segments, 100, 0);
        assert!(invalid.is_empty());
        assert_eq!(groups.len(), 2);
        assert!(
            groups
                .iter()
                .all(|group| validate_group(group, &dataset).is_ok())
        );
    }

    /// Old unpartitioned files and files of a field partition share shard 0, but merged they would
    /// claim the partition for rows that never followed it.
    #[test]
    fn never_groups_across_field_partitions() {
        let dataset = PhysicalDatasetId::from_string("dataset");
        let partitioned = FieldPartitions::new(vec![FieldPartition {
            field: "service".into(),
            scheme: PartitionScheme::Hash { buckets: 4 },
        }]);

        let mut segments = vec![
            segment("a", &dataset, 0, 10),
            segment("b", &dataset, 0, 10),
            segment("c", &dataset, 0, 10),
            segment("d", &dataset, 0, 10),
        ];

        for segment in &mut segments[2..] {
            segment.column_stats.partitions = partitioned.clone();
        }

        let (groups, _) = build_groups(segments, 100, 0);

        assert_eq!(groups.len(), 2);
        assert!(
            groups
                .iter()
                .all(|group| validate_group(group, &dataset).is_ok())
        );
        let merged = groups
            .iter()
            .map(|group| common_partitions(group))
            .collect::<Vec<_>>();

        assert_eq!(merged.len(), 2);
        assert!(merged.contains(&FieldPartitions::default()));
        assert!(merged.contains(&partitioned));
    }

    #[test]
    fn rejects_segment_outside_declared_partition() {
        let dataset = PhysicalDatasetId::from_string("dataset");
        let mut invalid = segment("x", &dataset, 0, 10);
        invalid.time_range.end = TimestampMicros(3_600_000_000);
        let (groups, invalid) = build_groups(vec![invalid], 100, 0);
        assert!(groups.is_empty());
        assert_eq!(invalid.len(), 1);
    }

    #[test]
    fn small_finished_days_merge_across_their_hours() {
        let dataset = PhysicalDatasetId::from_string("dataset");
        let hour = 3_600_000_000;
        let day = DAY_MICROS;

        let segments = vec![
            // Day 0: three hours, small together.
            segment("a", &dataset, 0, 10),
            segment("b", &dataset, hour, 10),
            segment("c", &dataset, 5 * hour, 10),
            // Day 1: one hour only, already one file.
            segment("d", &dataset, day, 10),
            // Day 2: two hours too large together.
            segment("e", &dataset, 2 * day, 60),
            segment("f", &dataset, 2 * day + hour, 60),
            // Day 3: not over long enough.
            segment("g", &dataset, 3 * day, 10),
            segment("h", &dataset, 3 * day + hour, 10),
        ];

        let groups = daily_groups(segments, 100, 4 * day);

        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].0.start_micros, 0);
        assert_eq!(groups[0].0.end_micros, day);
        assert_eq!(
            groups[0]
                .1
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b", "c"]
        );
        assert!(validate_day(&groups[0].1, &dataset, groups[0].0).is_ok());
        assert!(
            validate_day(
                &groups[0].1,
                &dataset,
                Partition {
                    start_micros: day,
                    end_micros: 2 * day,
                    shard: 0,
                }
            )
            .is_err()
        );
    }

    /// A segment that outweighs the others of its group is not written again to add them to it:
    /// they are merged on their own until together they outweigh it.
    #[test]
    fn a_large_segment_is_merged_again_only_with_as_much_new_data() {
        let dataset = PhysicalDatasetId::from_string("dataset");

        let grouped = |sizes: &[u64]| {
            let segments = sizes
                .iter()
                .enumerate()
                .map(|(index, size)| segment(&format!("s{index:02}"), &dataset, 0, *size))
                .collect::<Vec<_>>();

            build_groups(segments, 512, 0)
                .0
                .iter()
                .map(|group| {
                    group
                        .iter()
                        .map(|segment| segment.id.as_str().to_owned())
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        };

        assert_eq!(grouped(&[300, 30, 30, 30]), [["s01", "s02", "s03"]]);
        assert_eq!(grouped(&[300, 30]), Vec::<Vec<String>>::new());

        // Each segment that outweighs the smaller ones waits, not only the largest: a sweep soon
        // after every flush does not write the middle one again for each new file.
        assert_eq!(grouped(&[400, 120, 30, 30]), [["s02", "s03"]]);
        assert_eq!(grouped(&[30, 400, 30, 120]), [["s00", "s02"]]);
        assert_eq!(
            grouped(&[200, 150, 100]),
            [["s00".to_owned(), "s01".to_owned(), "s02".to_owned()]]
        );

        // The first group fills the target: the large one waits, the others merge.
        assert_eq!(
            grouped(&[300, 100, 100, 100, 100]),
            [
                vec!["s01".to_owned(), "s02".to_owned()],
                vec!["s03".to_owned(), "s04".to_owned()],
            ]
        );
    }

    /// Once its hour is over and no file has come for a while, a partition is merged whole: its
    /// large segment and the small ones that overlap it end as one file.
    #[test]
    fn a_written_partition_merges_its_large_segment_too() {
        let dataset = PhysicalDatasetId::from_string("dataset");
        let hour = 3_600_000_000;

        let grouped = |created: &[i64], now: i64| {
            let segments = created
                .iter()
                .zip([300, 30])
                .enumerate()
                .map(|(index, (created, size))| {
                    let mut segment = segment(&format!("s{index}"), &dataset, 0, size);
                    segment.created_at_micros = *created;
                    segment
                })
                .collect::<Vec<_>>();

            build_groups(segments, 512, now).0.len()
        };

        // Written: the hour is over and the last file came more than the quiet time ago.
        assert_eq!(grouped(&[hour, hour], hour + WRITTEN_AFTER_MICROS), 1);

        // A file came within the quiet time, or the hour is not over: the large one waits.
        assert_eq!(grouped(&[hour, hour + 1], hour + WRITTEN_AFTER_MICROS), 0);
        assert_eq!(grouped(&[0, 0], hour - 1), 0);
    }

    /// The newest partition is merged first: it is what most queries read.
    #[test]
    fn the_newest_partition_is_merged_first() {
        let dataset = PhysicalDatasetId::from_string("dataset");
        let hour = 3_600_000_000;

        let segments = (0..3)
            .flat_map(|index| {
                [
                    segment(&format!("a{index}"), &dataset, index * hour, 10),
                    segment(&format!("b{index}"), &dataset, index * hour, 10),
                ]
            })
            .collect::<Vec<_>>();

        let (groups, _) = build_groups(segments, 100, 0);

        assert_eq!(
            groups
                .iter()
                .map(|group| group[0].partition.start_micros)
                .collect::<Vec<_>>(),
            [2 * hour, hour, 0]
        );
    }

    /// A partition of two or more segments waits for a sweep until it is written, though no file
    /// comes: then it is merged whole.
    #[test]
    fn a_partition_waits_until_it_is_written() {
        let dataset = PhysicalDatasetId::from_string("dataset");
        let hour = 3_600_000_000;

        let created = |sizes: &[(i64, u64)]| {
            sizes
                .iter()
                .enumerate()
                .map(|(index, (created, size))| {
                    let mut segment = segment(&format!("s{index}"), &dataset, 0, *size);
                    segment.created_at_micros = *created;
                    segment
                })
                .collect::<Vec<_>>()
        };

        let pair = created(&[(hour, 300), (hour, 30)]);
        assert!(waiting(&pair, hour));
        assert!(!waiting(&pair, hour + WRITTEN_AFTER_MICROS));

        // One segment has nothing to wait for.
        assert!(!waiting(&created(&[(hour, 300)]), hour));
    }

    /// The windows of a merge stay within one budget however many inputs it reads, and an input
    /// of a merge of a few is read in the largest windows.
    #[test]
    fn a_merge_of_many_inputs_reads_each_in_smaller_windows() {
        assert_eq!(input_window_bytes(2), MAX_INPUT_WINDOW_BYTES);
        assert_eq!(input_window_bytes(64), MAX_INPUT_WINDOW_BYTES);
        assert_eq!(input_window_bytes(MAX_GROUP_SEGMENTS), 2 * 1024 * 1024);

        for inputs in [1, 63, 64, 65, 100, MAX_GROUP_SEGMENTS] {
            assert!(input_window_bytes(inputs) * inputs as u64 <= INPUT_WINDOWS_BYTES);
        }
    }

    #[test]
    fn a_group_reads_at_most_max_group_segments() {
        let dataset = PhysicalDatasetId::from_string("dataset");

        let segments = (0..2 * MAX_GROUP_SEGMENTS + 1)
            .map(|index| segment(&format!("s{index:03}"), &dataset, 0, 1))
            .collect::<Vec<_>>();

        let (groups, _) = build_groups(segments, u64::MAX, 0);

        assert_eq!(
            groups.iter().map(Vec::len).collect::<Vec<_>>(),
            vec![MAX_GROUP_SEGMENTS, MAX_GROUP_SEGMENTS]
        );
    }
}
