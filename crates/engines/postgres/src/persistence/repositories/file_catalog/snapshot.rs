// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! 跨 Dataset 一致性快照。
//!
//! 同一个 REPEATABLE READ 只读事务内读取版本号、WAL checkpoint、Active Segment
//! 与其 Artifact，保证 raw / rollup 等多数据集读到同一时点；调用方拿到快照后
//! 不再触碰活动 Catalog 状态。Files read once are kept and answered from again while their dataset
//! stays at the same version, see [`known`].

use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

use domain::storage::{
    Artifact, CatalogSnapshot, DataSegment, DatasetSelection, DatasetSnapshot, DatasetState,
    ObjectChecksum, ObjectKey, OrganizationScope, Partition, PartitionManifestPointer,
    PhysicalDatasetId, StoredObject, StreamDatasets, WalCheckpointView, WalSequence, WriterEpoch,
    WriterNodeId,
};
use kernel::{
    Error, Result,
    time::{TimeRange, TimestampMicros},
};
use sqlx::{PgConnection, PgPool, Row};

use super::{
    rows::{ARTIFACT_COLS, SEGMENT_COLS, artifact_from_row, segment_from_row, to_u64},
    sqlx_err,
};

mod known;

pub(super) use known::KnownDatasets;
use known::{KnownDataset, MAX_KNOWN_SEGMENTS};

/// The range every segment and manifest meets.
const EVER: TimeRange = TimeRange {
    start: TimestampMicros(i64::MIN),
    end: TimestampMicros(i64::MAX),
};

/// What a dataset's row and its checkpoints say, read in one statement.
struct Head {
    version: u64,
    checkpoints: Vec<WalCheckpointView>,
}

/// A dataset's files as the catalog holds them.
#[derive(Default)]
struct Files {
    segments: Vec<DataSegment>,
    manifests: Vec<PartitionManifestPointer>,
}

/// The files of the selected datasets at one moment. Every change to a dataset's files advances
/// its version in the same transaction, so files already read at the version the dataset still
/// has are answered from `known`; only the versions and the checkpoints are read then.
pub(super) async fn snapshot(
    pool: &PgPool,
    known: &KnownDatasets,
    scope: &OrganizationScope,
    selection: DatasetSelection,
) -> Result<CatalogSnapshot> {
    let missing = || Error::not_found("a selected physical dataset");

    snapshot_if_current(pool, known, scope, selection, &[])
        .await?
        .ok_or_else(missing)
}

/// The same, provided the active datasets of `streams` are the ones named: the statement that reads
/// the versions reads them too. `None` when they are not, or when a selected dataset is gone.
pub(super) async fn snapshot_if_current(
    pool: &PgPool,
    known: &KnownDatasets,
    scope: &OrganizationScope,
    selection: DatasetSelection,
    streams: &[StreamDatasets],
) -> Result<Option<CatalogSnapshot>> {
    if selection.dataset_ids.is_empty() {
        return Ok(Some(CatalogSnapshot::default()));
    }

    let ids: Vec<String> = selection
        .dataset_ids
        .iter()
        .map(|id| id.as_str().to_owned())
        .collect();

    // A horizontal shard is read by the compactor alone, each time anew.
    if selection.partition_shard.is_none() {
        let heads = {
            let mut conn = pool.acquire().await.map_err(sqlx_err)?;
            read_heads(&mut conn, scope, &ids, streams).await?
        };

        let Some(heads) = heads else {
            return Ok(None);
        };

        if let Some(found) = known.find(scope, &ids, &heads, selection.time_range) {
            return Ok(Some(assemble(&ids, heads, |id| {
                found[id].select(selection.time_range)
            })));
        }
    }

    let mut tx = sqlx::begin(pool).await.map_err(sqlx_err)?;

    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(sqlx_err)?;

    let Some(heads) = read_heads(&mut tx, scope, &ids, streams).await? else {
        return Ok(None);
    };

    if selection.partition_shard.is_some() {
        let range = Some(selection.time_range);
        let mut files = read_files(&mut tx, scope, &ids, range, selection.partition_shard).await?;
        tx.commit().await.map_err(sqlx_err)?;

        return Ok(Some(assemble(&ids, heads, |id| {
            files.remove(id).unwrap_or_default()
        })));
    }

    // Another range of the same version is asked for: the dataset is quiet, so all of its files are
    // read, unless they are many, and any range is answered from them until the next change.
    let whole = known.any_at_version(scope, &ids, &heads)
        && count_segments(&mut tx, scope, &ids).await? <= MAX_KNOWN_SEGMENTS;

    let range = (!whole).then_some(selection.time_range);
    let mut files = read_files(&mut tx, scope, &ids, range, None).await?;
    tx.commit().await.map_err(sqlx_err)?;

    let read = ids
        .iter()
        .map(|id| {
            let dataset = Arc::new(KnownDataset::new(
                heads[id].version,
                range,
                files.remove(id).unwrap_or_default(),
            ));

            known.keep(scope, id, dataset.clone());
            (id.clone(), dataset)
        })
        .collect::<HashMap<_, _>>();

    Ok(Some(assemble(&ids, heads, |id| {
        read[id].select(selection.time_range)
    })))
}

fn assemble(
    ids: &[String],
    mut heads: HashMap<String, Head>,
    mut files: impl FnMut(&String) -> Files,
) -> CatalogSnapshot {
    let datasets = ids
        .iter()
        .filter_map(|id| {
            let head = heads.remove(id)?;
            let Files {
                segments,
                manifests,
            } = files(id);

            Some(DatasetSnapshot {
                dataset_id: PhysicalDatasetId::from_string(id.clone()),
                catalog_version: head.version,
                wal_checkpoints: head.checkpoints,
                segments,
                manifests,
            })
        })
        .collect();

    CatalogSnapshot { datasets }
}

/// Every dataset's version and checkpoints, as of one statement. `None` when a dataset is gone, or
/// when the active datasets of `streams` are not the ones named.
async fn read_heads(
    conn: &mut PgConnection,
    scope: &OrganizationScope,
    ids: &[String],
    streams: &[StreamDatasets],
) -> Result<Option<HashMap<String, Head>>> {
    let stream_ids = streams
        .iter()
        .map(|stream| stream.stream_id.as_str().to_owned())
        .collect::<Vec<_>>();

    let rows = sqlx::query(
        "SELECT d.id, d.state, d.logical_stream_id, d.catalog_version, \
                c.writer_node_id, c.writer_epoch, c.committed_sequence \
         FROM physical_datasets d \
         LEFT JOIN wal_checkpoints c ON c.org_id = d.org_id AND c.dataset_id = d.id \
         WHERE d.org_id = $1 AND (d.id = ANY($2) OR d.logical_stream_id = ANY($3))",
    )
    .bind(scope.organization_id.as_str())
    .bind(ids)
    .bind(&stream_ids)
    .fetch_all(conn)
    .await
    .map_err(sqlx_err)?;

    let mut heads: HashMap<String, Head> = HashMap::with_capacity(ids.len());
    let mut active: BTreeSet<(String, String)> = BTreeSet::new();

    for row in &rows {
        let id: String = row.try_get("id").map_err(sqlx_err)?;
        let stream_id: String = row.try_get("logical_stream_id").map_err(sqlx_err)?;
        let state: String = row.try_get("state").map_err(sqlx_err)?;

        if state.parse::<DatasetState>()? == DatasetState::Active && stream_ids.contains(&stream_id)
        {
            active.insert((stream_id, id.clone()));
        }

        if !ids.contains(&id) {
            continue;
        }

        let version = to_u64(
            row.try_get::<i64, _>("catalog_version").map_err(sqlx_err)?,
            "catalog_version",
        )?;

        let head = heads.entry(id).or_insert_with(|| Head {
            version,
            checkpoints: Vec::new(),
        });

        // A dataset nothing was flushed to yet has one row without a checkpoint.
        let Some(node) = row
            .try_get::<Option<String>, _>("writer_node_id")
            .map_err(sqlx_err)?
        else {
            continue;
        };

        head.checkpoints.push(WalCheckpointView {
            writer_node_id: WriterNodeId::new(node),
            writer_epoch: WriterEpoch(to_u64(
                row.try_get::<i64, _>("writer_epoch").map_err(sqlx_err)?,
                "writer_epoch",
            )?),
            committed_sequence: WalSequence(to_u64(
                row.try_get::<i64, _>("committed_sequence")
                    .map_err(sqlx_err)?,
                "committed_sequence",
            )?),
        });
    }

    let named = streams
        .iter()
        .flat_map(|stream| {
            stream
                .active
                .iter()
                .map(|id| (stream.stream_id.as_str().to_owned(), id.as_str().to_owned()))
        })
        .collect::<BTreeSet<_>>();

    let current = active == named && ids.iter().all(|id| heads.contains_key(id));
    Ok(current.then_some(heads))
}

/// How many active segments the datasets hold together, counted no further than past
/// [`MAX_KNOWN_SEGMENTS`].
async fn count_segments(
    conn: &mut PgConnection,
    scope: &OrganizationScope,
    ids: &[String],
) -> Result<usize> {
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM (SELECT 1 FROM catalog_segments \
         WHERE org_id = $1 AND dataset_id = ANY($2) AND state = 'active' LIMIT $3) counted",
    )
    .bind(scope.organization_id.as_str())
    .bind(ids)
    .bind(MAX_KNOWN_SEGMENTS as i64 + 1)
    .fetch_one(conn)
    .await
    .map_err(sqlx_err)?;

    Ok(count as usize)
}

/// The active segments and manifests of each dataset, those that meet `range` when there is one.
async fn read_files(
    conn: &mut PgConnection,
    scope: &OrganizationScope,
    ids: &[String],
    range: Option<TimeRange>,
    partition_shard: Option<u16>,
) -> Result<HashMap<String, Files>> {
    let mut files: HashMap<String, Files> = HashMap::with_capacity(ids.len());

    for segment in read_segments(conn, scope, ids, range, partition_shard).await? {
        let dataset = segment.dataset_id.as_str().to_owned();
        files.entry(dataset).or_default().segments.push(segment);
    }

    for manifest in read_manifests(conn, scope, ids, range, partition_shard).await? {
        let dataset = manifest.dataset_id.as_str().to_owned();
        files.entry(dataset).or_default().manifests.push(manifest);
    }

    Ok(files)
}

async fn read_segments(
    conn: &mut PgConnection,
    scope: &OrganizationScope,
    ids: &[String],
    range: Option<TimeRange>,
    partition_shard: Option<u16>,
) -> Result<Vec<DataSegment>> {
    let range = range.unwrap_or(EVER);

    let mut statement = format!(
        "SELECT {SEGMENT_COLS} FROM catalog_segments \
         WHERE org_id = $1 AND dataset_id = ANY($2) AND state = 'active' \
           AND min_event <= $3 AND max_event >= $4"
    );

    if partition_shard.is_some() {
        statement.push_str(" AND partition_shard = $5");
    }

    statement.push_str(" ORDER BY partition_start, id");

    let mut query = sqlx::query(&statement)
        .bind(scope.organization_id.as_str())
        .bind(ids)
        .bind(range.end)
        .bind(range.start);

    if let Some(shard) = partition_shard {
        query = query.bind(shard as i16);
    }

    let rows = query.fetch_all(&mut *conn).await.map_err(sqlx_err)?;

    let segment_ids: Vec<String> = rows
        .iter()
        .map(|row| row.try_get::<String, _>("id").map_err(sqlx_err))
        .collect::<Result<_>>()?;

    if segment_ids.is_empty() {
        return Ok(Vec::new());
    }

    let artifact_rows = sqlx::query(&format!(
        "SELECT {ARTIFACT_COLS} FROM catalog_artifacts \
         WHERE org_id = $1 AND segment_id = ANY($2) AND state <> 'tombstoned'"
    ))
    .bind(scope.organization_id.as_str())
    .bind(&segment_ids)
    .fetch_all(conn)
    .await
    .map_err(sqlx_err)?;

    let mut artifacts: HashMap<String, Vec<Artifact>> = HashMap::new();

    for row in &artifact_rows {
        let (segment_id, artifact) = artifact_from_row(row)?;

        artifacts
            .entry(segment_id.as_str().to_owned())
            .or_default()
            .push(artifact);
    }

    rows.iter()
        .zip(&segment_ids)
        .map(|(row, id)| segment_from_row(row, artifacts.remove(id).unwrap_or_default()))
        .collect()
}

async fn read_manifests(
    conn: &mut PgConnection,
    scope: &OrganizationScope,
    ids: &[String],
    range: Option<TimeRange>,
    partition_shard: Option<u16>,
) -> Result<Vec<PartitionManifestPointer>> {
    let range = range.unwrap_or(EVER);

    let mut statement = "SELECT org_id, dataset_id, partition_start, \
         partition_end, partition_shard, generation, object_key, size_bytes, checksum, \
         etag, segment_count, created_at FROM partition_manifests \
         WHERE org_id = $1 AND dataset_id = ANY($2) AND state = 'active' \
           AND partition_start <= $3 AND partition_end >= $4"
        .to_owned();

    if partition_shard.is_some() {
        statement.push_str(" AND partition_shard = $5");
    }

    statement.push_str(" ORDER BY partition_start, generation");

    let mut query = sqlx::query(&statement)
        .bind(scope.organization_id.as_str())
        .bind(ids)
        .bind(range.end)
        .bind(range.start);

    if let Some(shard) = partition_shard {
        query = query.bind(shard as i16);
    }

    let rows = query.fetch_all(conn).await.map_err(sqlx_err)?;

    rows.iter()
        .map(|row| {
            Ok(PartitionManifestPointer {
                organization_id: scope.organization_id.clone(),
                dataset_id: PhysicalDatasetId::from_string(
                    row.try_get::<String, _>("dataset_id").map_err(sqlx_err)?,
                ),
                partition: Partition {
                    start_micros: row
                        .try_get::<TimestampMicros, _>("partition_start")
                        .map_err(sqlx_err)?
                        .0,
                    end_micros: row
                        .try_get::<TimestampMicros, _>("partition_end")
                        .map_err(sqlx_err)?
                        .0,
                    shard: row.try_get::<i16, _>("partition_shard").map_err(sqlx_err)? as u16,
                },
                generation: to_u64(
                    row.try_get::<i64, _>("generation").map_err(sqlx_err)?,
                    "manifest generation",
                )?,
                object: StoredObject {
                    key: ObjectKey::from_string(
                        row.try_get::<String, _>("object_key").map_err(sqlx_err)?,
                    ),
                    size_bytes: to_u64(
                        row.try_get::<i64, _>("size_bytes").map_err(sqlx_err)?,
                        "manifest size_bytes",
                    )?,
                    checksum: ObjectChecksum::from_string(
                        row.try_get::<String, _>("checksum").map_err(sqlx_err)?,
                    ),
                    etag: row.try_get("etag").map_err(sqlx_err)?,
                },
                segment_count: row.try_get::<i32, _>("segment_count").map_err(sqlx_err)? as u32,
                created_at_micros: row
                    .try_get::<TimestampMicros, _>("created_at")
                    .map_err(sqlx_err)?
                    .0,
            })
        })
        .collect()
}

pub(super) async fn wal_checkpoints(
    pool: &PgPool,
    scope: &OrganizationScope,
    dataset_id: &PhysicalDatasetId,
) -> Result<Vec<WalCheckpointView>> {
    let rows = sqlx::query(
        "SELECT writer_node_id, writer_epoch, committed_sequence \
         FROM wal_checkpoints WHERE org_id = $1 AND dataset_id = $2",
    )
    .bind(scope.organization_id.as_str())
    .bind(dataset_id.as_str())
    .fetch_all(pool)
    .await
    .map_err(sqlx_err)?;

    rows.iter()
        .map(|row| {
            Ok(WalCheckpointView {
                writer_node_id: WriterNodeId::new(
                    row.try_get::<String, _>("writer_node_id")
                        .map_err(sqlx_err)?,
                ),
                writer_epoch: WriterEpoch(to_u64(
                    row.try_get::<i64, _>("writer_epoch").map_err(sqlx_err)?,
                    "writer_epoch",
                )?),
                committed_sequence: WalSequence(to_u64(
                    row.try_get::<i64, _>("committed_sequence")
                        .map_err(sqlx_err)?,
                    "committed_sequence",
                )?),
            })
        })
        .collect()
}
