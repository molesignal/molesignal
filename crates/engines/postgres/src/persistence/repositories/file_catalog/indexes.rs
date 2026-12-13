// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! The indexes of an active segment rebuilt under its stream's current index settings. The
//! segment keeps its id, rows and primary file; its column statistics are overwritten, its live
//! Tantivy index is tombstoned and queued for GC, and the rebuilt archive, if there is one, takes
//! its place. All of it in one transaction under the dataset's version lock, so it is serialized
//! with compaction, sealing and retention, and conflicts once any of them retired the segment.

use domain::storage::{
    ArtifactRole, ArtifactState, GcReason, ObjectChecksum, ObjectKey, OrganizationScope,
    ReplaceSegmentIndexes, SegmentState, type_id,
};
use kernel::{Error, Result, time::TimestampMicros};
use sqlx::{PgPool, Row, types::Json};

use super::{
    sqlx_err,
    writes::{bump_dataset_version, enqueue_object_gc, insert_artifact, lock_dataset_version},
};

pub(super) async fn replace_segment_indexes(
    pool: &PgPool,
    scope: &OrganizationScope,
    command: ReplaceSegmentIndexes,
) -> Result<u64> {
    if let Some(archive) = &command.archive
        && (archive.role != ArtifactRole::Index
            || archive.artifact_type.as_str() != type_id::builtin::ARTIFACT_TANTIVY
            || archive.state != ArtifactState::Ready)
    {
        return Err(Error::invalid(
            "a rebuilt segment archive must be a ready Tantivy index",
        ));
    }

    let mut tx = sqlx::begin(pool).await.map_err(sqlx_err)?;
    let current = lock_dataset_version(&mut tx, scope, &command.dataset_id).await?;

    let new_version = current
        .checked_add(1)
        .ok_or_else(|| Error::internal("catalog version overflow"))?;

    let row = sqlx::query(
        "SELECT s.state, a.id AS primary_id, a.checksum AS primary_checksum
         FROM catalog_segments s
         JOIN catalog_artifacts a ON a.org_id = s.org_id AND a.segment_id = s.id
              AND a.role = 'primary_data'
         WHERE s.org_id = $1 AND s.dataset_id = $2 AND s.id = $3
         FOR UPDATE OF s",
    )
    .bind(scope.organization_id.as_str())
    .bind(command.dataset_id.as_str())
    .bind(command.segment_id.as_str())
    .fetch_optional(&mut *tx)
    .await
    .map_err(sqlx_err)?
    .ok_or_else(|| {
        Error::not_found(format!(
            "segment {} of dataset {}",
            command.segment_id, command.dataset_id
        ))
    })?;

    let state = row.try_get::<String, _>("state").map_err(sqlx_err)?;

    if state.parse::<SegmentState>()? != SegmentState::Active {
        return Err(Error::conflict(format!(
            "segment {} was already {state}; its indexes are not rebuilt in place",
            command.segment_id
        )));
    }

    let primary_id = row.try_get::<String, _>("primary_id").map_err(sqlx_err)?;
    let primary_checksum = row
        .try_get::<String, _>("primary_checksum")
        .map_err(sqlx_err)?;

    if let Some(archive) = &command.archive
        && (archive.source_artifact_id.as_ref().map(|id| id.as_str()) != Some(primary_id.as_str())
            || archive.source_checksum.as_ref().map(ObjectChecksum::as_str)
                != Some(primary_checksum.as_str()))
    {
        return Err(Error::invalid(format!(
            "rebuilt archive of segment {} was not built from its primary file",
            command.segment_id
        )));
    }

    let replaced = sqlx::query(
        "UPDATE catalog_artifacts SET state = 'tombstoned', updated_at = $4 \
         WHERE org_id = $1 AND segment_id = $2 AND role = 'index' AND artifact_type = $3 \
           AND state <> 'tombstoned' \
         RETURNING object_key, checksum",
    )
    .bind(scope.organization_id.as_str())
    .bind(command.segment_id.as_str())
    .bind(type_id::builtin::ARTIFACT_TANTIVY)
    .bind(TimestampMicros::now())
    .fetch_all(&mut *tx)
    .await
    .map_err(sqlx_err)?;

    for row in &replaced {
        let key = ObjectKey::from_string(row.try_get::<String, _>("object_key").map_err(sqlx_err)?);
        let checksum =
            ObjectChecksum::from_string(row.try_get::<String, _>("checksum").map_err(sqlx_err)?);

        enqueue_object_gc(
            &mut tx,
            scope,
            &key,
            Some(&checksum),
            GcReason::IndexRebuilt,
            command.gc_not_before_micros,
        )
        .await?;
    }

    sqlx::query(
        "UPDATE catalog_segments SET column_stats = $4 \
         WHERE org_id = $1 AND dataset_id = $2 AND id = $3",
    )
    .bind(scope.organization_id.as_str())
    .bind(command.dataset_id.as_str())
    .bind(command.segment_id.as_str())
    .bind(Json(&command.column_stats))
    .execute(&mut *tx)
    .await
    .map_err(sqlx_err)?;

    if let Some(archive) = &command.archive {
        insert_artifact(&mut tx, scope, &command.segment_id, archive).await?;
    }

    bump_dataset_version(&mut tx, scope, &command.dataset_id, new_version).await?;
    tx.commit().await.map_err(sqlx_err)?;
    Ok(new_version)
}
