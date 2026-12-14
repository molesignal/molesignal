// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! `agent_knowledge_revisions`: one row for each change of a knowledge file. The latest
//! [`MAX_REVISIONS`] of a path are kept, and older than [`REVISION_DAYS`] only the newest one, so
//! a deleted file can always be restored.

use agent::{
    knowledge::{
        KnowledgeAuthor, KnowledgeRevision, MAX_REVISIONS, REVISION_DAYS, RevisionAction,
        normalize_path,
    },
    scope::Scope,
};
use kernel::{Error, Result, ids::Id, time::TimestampMicros};
use sqlx::{PgConnection, PgPool, Row, postgres::PgRow};

use super::knowledge_scope;
use crate::sqlx_err;

const DAY_MICROS: i64 = 86_400 * 1_000_000;
/// At most this many deleted files are listed.
const DELETED_LIMIT: i64 = 100;
const META_COLUMNS: &str =
    "id, path, action, size_bytes, content_hash, previous_path, chat_id, created_by, created_at";

/// One change to record.
pub(super) struct Change<'a> {
    pub path: &'a str,
    pub action: RevisionAction,
    pub content: &'a str,
    pub hash: &'a str,
    pub previous_path: Option<&'a str>,
}

pub(super) async fn record(
    connection: &mut PgConnection,
    org_id: &Id,
    key: &str,
    change: &Change<'_>,
    author: &KnowledgeAuthor,
    now: TimestampMicros,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO agent_knowledge_revisions
            (id, org_id, scope_key, path, action, content, size_bytes, content_hash,
             previous_path, chat_id, created_by, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
    )
    .bind(Id::new().0)
    .bind(&org_id.0)
    .bind(key)
    .bind(change.path)
    .bind(change.action.as_str())
    .bind(change.content)
    .bind(change.content.len() as i64)
    .bind(change.hash)
    .bind(change.previous_path)
    .bind(author.chat.as_ref().map(|chat| chat.0.as_str()))
    .bind(&author.user.0)
    .bind(now)
    .execute(&mut *connection)
    .await
    .map_err(sqlx_err)?;

    Ok(())
}

/// A renamed file takes its history to its new path.
pub(super) async fn follow(
    connection: &mut PgConnection,
    org_id: &Id,
    key: &str,
    from: &str,
    to: &str,
) -> Result<()> {
    sqlx::query(
        "UPDATE agent_knowledge_revisions SET path = $4
         WHERE org_id = $1 AND scope_key = $2 AND path = $3",
    )
    .bind(&org_id.0)
    .bind(key)
    .bind(from)
    .bind(to)
    .execute(&mut *connection)
    .await
    .map_err(sqlx_err)?;

    Ok(())
}

/// Drops what is past keeping in the base.
pub(super) async fn trim(
    connection: &mut PgConnection,
    org_id: &Id,
    key: &str,
    now: TimestampMicros,
) -> Result<()> {
    sqlx::query(
        "DELETE FROM agent_knowledge_revisions WHERE id IN (
             SELECT id FROM (
                 SELECT id, created_at,
                        row_number() OVER (PARTITION BY path ORDER BY created_at DESC, id DESC) AS n
                 FROM agent_knowledge_revisions
                 WHERE org_id = $1 AND scope_key = $2
             ) ranked
             WHERE n > $3 OR (n > 1 AND created_at < $4)
         )",
    )
    .bind(&org_id.0)
    .bind(key)
    .bind(MAX_REVISIONS as i64)
    .bind(TimestampMicros(now.0 - REVISION_DAYS * DAY_MICROS))
    .execute(&mut *connection)
    .await
    .map_err(sqlx_err)?;

    Ok(())
}

fn revision_row(row: &PgRow, with_content: bool) -> Result<KnowledgeRevision> {
    let action: String = row.try_get("action").map_err(sqlx_err)?;

    Ok(KnowledgeRevision {
        id: Id(row.try_get("id").map_err(sqlx_err)?),
        path: row.try_get("path").map_err(sqlx_err)?,
        action: RevisionAction::parse(&action)
            .ok_or_else(|| Error::internal(format!("unknown knowledge revision `{action}`")))?,
        size_bytes: row.try_get("size_bytes").map_err(sqlx_err)?,
        content_hash: row.try_get("content_hash").map_err(sqlx_err)?,
        previous_path: row.try_get("previous_path").map_err(sqlx_err)?,
        chat_id: row
            .try_get::<Option<String>, _>("chat_id")
            .map_err(sqlx_err)?
            .map(Id),
        created_by: Id(row.try_get("created_by").map_err(sqlx_err)?),
        created_at: row
            .try_get::<TimestampMicros, _>("created_at")
            .map_err(sqlx_err)?,
        content: if with_content {
            Some(row.try_get("content").map_err(sqlx_err)?)
        } else {
            None
        },
    })
}

pub(super) async fn history(
    pool: &PgPool,
    org_id: &Id,
    scope: &Scope,
    path: &str,
) -> Result<Vec<KnowledgeRevision>> {
    knowledge_scope(scope)?;
    let path = normalize_path(path)?;

    let rows = sqlx::query(&format!(
        "SELECT {META_COLUMNS} FROM agent_knowledge_revisions
         WHERE org_id = $1 AND scope_key = $2 AND path = $3
         ORDER BY created_at DESC, id DESC
         LIMIT $4"
    ))
    .bind(&org_id.0)
    .bind(scope.key())
    .bind(&path)
    .bind(MAX_REVISIONS as i64)
    .fetch_all(pool)
    .await
    .map_err(sqlx_err)?;

    rows.iter().map(|row| revision_row(row, false)).collect()
}

pub(super) async fn revision(
    pool: &PgPool,
    org_id: &Id,
    scope: &Scope,
    id: &Id,
) -> Result<Option<KnowledgeRevision>> {
    knowledge_scope(scope)?;

    sqlx::query(&format!(
        "SELECT {META_COLUMNS}, content FROM agent_knowledge_revisions
         WHERE org_id = $1 AND scope_key = $2 AND id = $3"
    ))
    .bind(&org_id.0)
    .bind(scope.key())
    .bind(&id.0)
    .fetch_optional(pool)
    .await
    .map_err(sqlx_err)?
    .map(|row| revision_row(&row, true))
    .transpose()
}

pub(super) async fn deleted(
    pool: &PgPool,
    org_id: &Id,
    scope: &Scope,
) -> Result<Vec<KnowledgeRevision>> {
    knowledge_scope(scope)?;

    let rows = sqlx::query(&format!(
        "SELECT * FROM (
             SELECT DISTINCT ON (path) {META_COLUMNS}
             FROM agent_knowledge_revisions r
             WHERE org_id = $1 AND scope_key = $2
               AND NOT EXISTS (
                   SELECT 1 FROM agent_knowledge_files f
                   WHERE f.org_id = r.org_id AND f.scope_key = r.scope_key AND f.path = r.path
               )
             ORDER BY path, created_at DESC, id DESC
         ) latest
         WHERE action = 'deleted'
         ORDER BY created_at DESC
         LIMIT $3"
    ))
    .bind(&org_id.0)
    .bind(scope.key())
    .bind(DELETED_LIMIT)
    .fetch_all(pool)
    .await
    .map_err(sqlx_err)?;

    rows.iter().map(|row| revision_row(row, false)).collect()
}
