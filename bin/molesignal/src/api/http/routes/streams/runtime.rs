// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Runtime storage summary for logical streams.

use agent::telemetry::AGENT_STREAM;
use axum::{
    Extension, Json,
    extract::{Query, State},
};
use domain::{
    iam::{IamContext, permission},
    storage::{QueryFile, logical_query_dataset_types},
    stream::{StreamDefinition, StreamType},
};
use kernel::{
    Result,
    time::{TimeRange, TimestampMicros},
};
use serde::{Deserialize, Serialize};

use crate::{api::AppState, infra::query::catalog_source::StreamSnapshotSelection};

const DEFAULT_WINDOW_SECS: i64 = 24 * 60 * 60;
const MIN_WINDOW_SECS: i64 = 60 * 60;
const MAX_WINDOW_SECS: i64 = 7 * 24 * 60 * 60;
const DEFAULT_BUCKET_COUNT: usize = 24;
const MIN_BUCKET_COUNT: usize = 6;
const MAX_BUCKET_COUNT: usize = 48;
const HEALTHY_LAG_MICROS: i64 = 15 * 60 * 1_000_000;
const INTERRUPTED_LAG_MICROS: i64 = 2 * 60 * 60 * 1_000_000;

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RuntimeParams {
    window_secs: Option<i64>,
    bucket_count: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum RuntimeStatus {
    Healthy,
    Idle,
    Delayed,
    Interrupted,
    Unused,
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeBucket {
    start_time: i64,
    end_time: i64,
    rows: u64,
    stored_bytes: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct StreamRuntime {
    id: String,
    name: String,
    stream_type: StreamType,
    status: RuntimeStatus,
    rows: u64,
    stored_bytes: u64,
    current_stored_bytes: u64,
    total_rows: u64,
    /// Cumulative canonical pre-transformation bytes committed since metering began.
    collected_bytes: Option<u64>,
    collected_bytes_complete: bool,
    index_bytes: u64,
    /// 改了已有字段的索引以后，索引还按旧设置建的文件数：后台补建到它为 0。
    stale_index_files: u64,
    first_received_at: Option<i64>,
    last_received_at: Option<i64>,
    stats_available: bool,
    buckets: Vec<RuntimeBucket>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct StreamRuntimeResponse {
    generated_at: i64,
    window_start: i64,
    window_end: i64,
    window_secs: i64,
    streams: Vec<StreamRuntime>,
}

#[permission(any("streams.read", "sys.telemetry.read"))]
pub(super) async fn handle(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Query(params): Query<RuntimeParams>,
) -> Result<Json<StreamRuntimeResponse>> {
    let window_secs = params
        .window_secs
        .unwrap_or(DEFAULT_WINDOW_SECS)
        .clamp(MIN_WINDOW_SECS, MAX_WINDOW_SECS);

    let bucket_count = params
        .bucket_count
        .unwrap_or(DEFAULT_BUCKET_COUNT)
        .clamp(MIN_BUCKET_COUNT, MAX_BUCKET_COUNT);

    let generated_at = TimestampMicros::now();

    let window = TimeRange::new(
        TimestampMicros(
            generated_at
                .0
                .saturating_sub(window_secs.saturating_mul(1_000_000)),
        ),
        generated_at,
    );

    let definitions = state
        .telemetry
        .streams
        .list(&ctx.org_id)
        .await?
        .into_iter()
        .filter(|definition| definition.stream_type != StreamType::EXTEND)
        .filter(|definition| super::audit::shows(&ctx, &definition.name))
        .collect::<Vec<_>>();

    // Include backfilled events that predate the stream definition.
    let lifetime = TimeRange::new(TimestampMicros(i64::MIN), TimestampMicros(i64::MAX));

    let selections = definitions
        .iter()
        .map(|definition| {
            Ok(StreamSnapshotSelection::new(
                definition.clone(),
                logical_query_dataset_types(definition.stream_type)?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;

    let intake_usage = match state.storage.catalog_query.intake_usage(&ctx.org_id).await {
        Ok(usage) => usage
            .into_iter()
            .map(|usage| (usage.dataset_id.clone(), usage))
            .collect::<std::collections::HashMap<_, _>>(),
        Err(error) => {
            tracing::warn!(org_id = %ctx.org_id.0, %error, "stream intake accounting unavailable");
            std::collections::HashMap::new()
        }
    };

    // 改过已有字段索引的数据流，与改的时刻。
    let mut index_changes = std::collections::HashMap::new();

    for definition in &definitions {
        if let Ok(settings) = state.telemetry.streams.get_settings(&definition.id).await
            && let Some(changed_at) = settings.index_changed_at
        {
            index_changes.insert(definition.id.clone(), changed_at);
        }
    }

    let mut streams: Vec<StreamRuntime> = match state
        .storage
        .catalog_query
        .snapshot_streams(&selections, lifetime)
        .await
    {
        Ok(snapshots) => definitions
            .into_iter()
            .zip(snapshots)
            .map(|(definition, snapshot)| {
                let files = snapshot.files();
                let changed_at = index_changes.get(&definition.id).copied();

                let mut runtime =
                    summarize_runtime(definition, &files, window, generated_at.0, bucket_count);

                runtime.stale_index_files =
                    changed_at.map_or(0, |changed_at| stale_index_files(&files, changed_at));

                if let Ok(primary_type) = domain::storage::primary_dataset_type(runtime.stream_type)
                    && let Some(dataset) = snapshot.dataset(&primary_type)
                    && let Some(usage) = intake_usage.get(&dataset.dataset_id)
                {
                    runtime.collected_bytes = usage.collected_bytes;
                    runtime.collected_bytes_complete = usage.complete;

                    if let Some(committed_at) = usage.last_committed_at {
                        arrived_at(&mut runtime, committed_at.0, generated_at.0);
                    }
                }

                runtime.index_bytes = snapshot.datasets.iter().fold(0_u64, |total, dataset| {
                    total.saturating_add(dataset.index_bytes)
                });

                runtime
            })
            .collect(),
        Err(error) => {
            tracing::warn!(
                org_id = %ctx.org_id.0,
                %error,
                "stream runtime catalog snapshot failed"
            );

            definitions
                .into_iter()
                .map(|definition| unavailable_runtime(definition, window, bucket_count))
                .collect()
        }
    };

    streams.sort_by(|a, b| {
        runtime_status_rank(a.status)
            .cmp(&runtime_status_rank(b.status))
            .then(b.rows.cmp(&a.rows))
            .then(a.name.cmp(&b.name))
    });

    Ok(Json(StreamRuntimeResponse {
        generated_at: generated_at.0,
        window_start: window.start.0,
        window_end: window.end.0,
        window_secs,
        streams,
    }))
}

fn summarize_runtime(
    definition: StreamDefinition,
    files: &[QueryFile],
    window: TimeRange,
    generated_at_micros: i64,
    bucket_count: usize,
) -> StreamRuntime {
    let mut rows = 0_u64;
    let mut stored_bytes = 0_u64;
    let mut current_stored_bytes = 0_u64;
    let mut first_received_at_micros: Option<i64> = None;
    let mut last_received_at_micros: Option<i64> = None;
    let mut buckets = runtime_buckets(window, bucket_count);

    for file in files {
        current_stored_bytes = current_stored_bytes.saturating_add(file.size_bytes);

        first_received_at_micros = Some(
            first_received_at_micros.map_or(file.time_range.start.0, |current| {
                current.min(file.time_range.start.0)
            }),
        );

        last_received_at_micros = Some(
            last_received_at_micros.map_or(file.time_range.end.0, |current| {
                current.max(file.time_range.end.0)
            }),
        );

        let Some((file_rows, file_bytes, overlap_start, overlap_end)) =
            runtime_file_contribution(file, window)
        else {
            continue;
        };

        rows = rows.saturating_add(file_rows);
        stored_bytes = stored_bytes.saturating_add(file_bytes);
        let midpoint = overlap_start.saturating_add(overlap_end.saturating_sub(overlap_start) / 2);
        let index = runtime_bucket_index(window, bucket_count, midpoint);
        buckets[index].rows = buckets[index].rows.saturating_add(file_rows);
        buckets[index].stored_bytes = buckets[index].stored_bytes.saturating_add(file_bytes);
    }

    let status = runtime_status(
        &definition.name,
        last_received_at_micros,
        generated_at_micros,
    );

    StreamRuntime {
        id: definition.id.0,
        name: definition.name,
        stream_type: definition.stream_type,
        status,
        rows,
        stored_bytes,
        current_stored_bytes,
        total_rows: files
            .iter()
            .fold(0_u64, |total, file| total.saturating_add(file.rows)),
        collected_bytes: None,
        collected_bytes_complete: false,
        index_bytes: 0,
        stale_index_files: 0,
        first_received_at: first_received_at_micros,
        last_received_at: last_received_at_micros,
        stats_available: true,
        buckets,
    }
}

/// Bases the stream's last arrival and status on when its data last arrived, `committed_at`, the
/// latest flush on record, instead of the latest event time: backfilled events, or a sender whose
/// clock is behind, are still arriving data. Without a record the event time stands in.
fn arrived_at(runtime: &mut StreamRuntime, committed_at: i64, generated_at_micros: i64) {
    runtime.last_received_at = Some(committed_at);
    runtime.status = runtime_status(&runtime.name, Some(committed_at), generated_at_micros);
}

fn unavailable_runtime(
    definition: StreamDefinition,
    window: TimeRange,
    bucket_count: usize,
) -> StreamRuntime {
    StreamRuntime {
        id: definition.id.0,
        name: definition.name,
        stream_type: definition.stream_type,
        status: RuntimeStatus::Unknown,
        rows: 0,
        stored_bytes: 0,
        current_stored_bytes: 0,
        total_rows: 0,
        collected_bytes: None,
        collected_bytes_complete: false,
        index_bytes: 0,
        stale_index_files: 0,
        first_received_at: None,
        last_received_at: None,
        stats_available: false,
        buckets: runtime_buckets(window, bucket_count),
    }
}

/// 索引还按 `changed_at` 之前的设置建的文件数；没记下建索引时刻的文件也算。
fn stale_index_files(files: &[QueryFile], changed_at: i64) -> u64 {
    files
        .iter()
        .filter(|file| file.indexed_at_micros.unwrap_or(i64::MIN) < changed_at)
        .count() as u64
}

fn runtime_status(
    stream_name: &str,
    last_received_at_micros: Option<i64>,
    generated_at_micros: i64,
) -> RuntimeStatus {
    match last_received_at_micros {
        Some(last) if last >= generated_at_micros.saturating_sub(HEALTHY_LAG_MICROS) => {
            RuntimeStatus::Healthy
        }
        // Agent traces are emitted once per completed agent response. A quiet
        // period is expected and must not be reported as a broken continuous feed.
        Some(_) if stream_name == AGENT_STREAM => RuntimeStatus::Idle,
        Some(last) if last >= generated_at_micros.saturating_sub(INTERRUPTED_LAG_MICROS) => {
            RuntimeStatus::Delayed
        }
        Some(_) => RuntimeStatus::Interrupted,
        None => RuntimeStatus::Unused,
    }
}

fn runtime_file_contribution(file: &QueryFile, window: TimeRange) -> Option<(u64, u64, i64, i64)> {
    if !file.time_range.overlaps(window) {
        return None;
    }

    let overlap_start = file.time_range.start.0.max(window.start.0);
    let overlap_end = file.time_range.end.0.min(window.end.0);

    let file_duration = file
        .time_range
        .end
        .0
        .saturating_sub(file.time_range.start.0);

    if file_duration <= 0 {
        return Some((file.rows, file.size_bytes, overlap_start, overlap_end));
    }

    let overlap_duration = overlap_end.saturating_sub(overlap_start);

    if overlap_duration <= 0 {
        return None;
    }

    let ratio = (overlap_duration as f64 / file_duration as f64).clamp(0.0, 1.0);

    Some((
        runtime_prorate(file.rows, ratio),
        runtime_prorate(file.size_bytes, ratio),
        overlap_start,
        overlap_end,
    ))
}

fn runtime_prorate(value: u64, ratio: f64) -> u64 {
    if value == 0 || ratio <= 0.0 {
        return 0;
    }

    if ratio >= 1.0 {
        return value;
    }

    ((value as f64 * ratio).round() as u64).max(1).min(value)
}

fn runtime_buckets(window: TimeRange, bucket_count: usize) -> Vec<RuntimeBucket> {
    let duration = window.duration_micros().max(1);

    (0..bucket_count)
        .map(|index| {
            let start_micros = window
                .start
                .0
                .saturating_add(((duration as i128 * index as i128) / bucket_count as i128) as i64);

            let end_micros = if index + 1 == bucket_count {
                window.end.0
            } else {
                window.start.0.saturating_add(
                    ((duration as i128 * (index + 1) as i128) / bucket_count as i128) as i64,
                )
            };

            RuntimeBucket {
                start_time: start_micros,
                end_time: end_micros,
                rows: 0,
                stored_bytes: 0,
            }
        })
        .collect()
}

fn runtime_bucket_index(window: TimeRange, bucket_count: usize, timestamp_micros: i64) -> usize {
    let duration = window.duration_micros().max(1);

    let offset = timestamp_micros
        .saturating_sub(window.start.0)
        .clamp(0, duration.saturating_sub(1));

    (((offset as i128 * bucket_count as i128) / duration as i128) as usize)
        .min(bucket_count.saturating_sub(1))
}

fn runtime_status_rank(status: RuntimeStatus) -> u8 {
    match status {
        RuntimeStatus::Unknown => 0,
        RuntimeStatus::Interrupted => 1,
        RuntimeStatus::Delayed => 2,
        RuntimeStatus::Healthy => 3,
        RuntimeStatus::Idle => 4,
        RuntimeStatus::Unused => 5,
    }
}

#[cfg(test)]
mod tests {
    use domain::{storage::primary_dataset_type, stream::Schema};
    use kernel::ids::Id;
    use serde_json::Map;

    use super::*;

    fn definition() -> StreamDefinition {
        StreamDefinition {
            id: Id::from_string("stream-1"),
            org_id: Id::from_string("org-1"),
            name: "app_logs".into(),
            stream_type: StreamType::LOGS,
            schema: Schema { fields: Vec::new() },
            retention: None,
            created_at: TimestampMicros(0),
            updated_at: TimestampMicros(0),
        }
    }

    fn file(start: i64, end: i64, rows: u64, bytes: u64) -> QueryFile {
        QueryFile {
            id: Id::new(),
            org_id: Id::from_string("org-1"),
            stream: "app_logs".into(),
            stream_type: StreamType::LOGS,
            dataset_type: primary_dataset_type(StreamType::LOGS).unwrap(),
            object_key: "test.parquet".into(),
            checksum: None,
            etag: None,
            time_range: TimeRange::new(TimestampMicros(start), TimestampMicros(end)),
            rows,
            size_bytes: bytes,
            min_values: Map::new(),
            max_values: Map::new(),
            value_sets: Map::new(),
            address_ranges: Map::new(),
            null_counts: Map::new(),
            indexed_at_micros: None,
            shard: None,
            clustering: Default::default(),
        }
    }

    /// 改了已有字段的索引以后，建索引早于改动的文件（没记下时刻的也算）等着后台补建。
    #[test]
    fn files_indexed_before_the_change_are_counted_as_stale() {
        let mut files = vec![file(0, 1, 1, 1), file(1, 2, 1, 1), file(2, 3, 1, 1)];
        files[0].indexed_at_micros = Some(10);
        files[1].indexed_at_micros = Some(30);

        assert_eq!(stale_index_files(&files, 20), 2);
        assert_eq!(stale_index_files(&files, 5), 1);
    }

    #[test]
    fn separates_window_storage_from_current_storage() {
        let window = TimeRange::new(TimestampMicros(100), TimestampMicros(200));
        let files = vec![file(0, 50, 10, 100), file(150, 250, 20, 200)];
        let summary = summarize_runtime(definition(), &files, window, 200, 4);

        assert_eq!(summary.rows, 10);
        assert_eq!(summary.stored_bytes, 100);
        assert_eq!(summary.current_stored_bytes, 300);
        assert_eq!(summary.total_rows, 30);
        assert_eq!(summary.collected_bytes, None);
        assert_eq!(summary.first_received_at, Some(0));
        assert_eq!(summary.last_received_at, Some(250));
        assert_eq!(
            summary
                .buckets
                .iter()
                .map(|bucket| bucket.rows)
                .sum::<u64>(),
            10
        );
    }

    /// 回填的旧事件正在写入：按 flush 提交的时刻算到达，不按事件时间判成中断。
    #[test]
    fn backfilled_events_arriving_now_are_healthy() {
        let now = 10 * INTERRUPTED_LAG_MICROS;
        let window = TimeRange::new(
            TimestampMicros(now - INTERRUPTED_LAG_MICROS),
            TimestampMicros(now),
        );

        let mut runtime = summarize_runtime(definition(), &[file(0, 100, 10, 100)], window, now, 4);
        assert_eq!(runtime.status, RuntimeStatus::Interrupted);

        arrived_at(&mut runtime, now - 1_000_000, now);
        assert_eq!(runtime.status, RuntimeStatus::Healthy);
        assert_eq!(runtime.last_received_at, Some(now - 1_000_000));
    }

    #[test]
    fn status_distinguishes_delayed_interrupted_and_unused() {
        let now = 10 * INTERRUPTED_LAG_MICROS;
        assert_eq!(
            runtime_status("app_logs", Some(now), now),
            RuntimeStatus::Healthy
        );
        assert_eq!(
            runtime_status("app_logs", Some(now - HEALTHY_LAG_MICROS - 1), now),
            RuntimeStatus::Delayed
        );
        assert_eq!(
            runtime_status("app_logs", Some(now - INTERRUPTED_LAG_MICROS - 1), now,),
            RuntimeStatus::Interrupted
        );
        assert_eq!(runtime_status("app_logs", None, now), RuntimeStatus::Unused);
    }

    #[test]
    fn event_driven_agent_stream_becomes_idle_instead_of_interrupted() {
        let now = 10 * INTERRUPTED_LAG_MICROS;
        assert_eq!(
            runtime_status(AGENT_STREAM, Some(now - HEALTHY_LAG_MICROS - 1), now),
            RuntimeStatus::Idle
        );
        assert_eq!(
            runtime_status(AGENT_STREAM, None, now),
            RuntimeStatus::Unused
        );
    }
}
