// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Writing, deleting and renaming knowledge files, each change with its revision, in one
//! transaction that holds the base's rows.

use std::collections::HashMap;

use agent::{
    knowledge::{
        Expect, KnowledgeAuthor, KnowledgeWrite, RevisionAction, check_content, check_quota,
        content_hash, normalize_path,
        outline::{outline, relink},
    },
    scope::Scope,
};
use kernel::{Error, Result, ids::Id, time::TimestampMicros};
use sqlx::{PgConnection, PgPool, Row, types::Json};

use super::{knowledge_scope, revisions};
use crate::{is_unique_violation, sqlx_err};

/// A file of the base as it is before the change: size and content hash.
struct Held {
    size: usize,
    hash: String,
}

/// Locks the base's rows: writes to the same base queue, so the quota is counted right.
async fn lock(
    connection: &mut PgConnection,
    org_id: &Id,
    key: &str,
) -> Result<HashMap<String, Held>> {
    let rows = sqlx::query(
        "SELECT path, size_bytes, content_hash FROM agent_knowledge_files
         WHERE org_id = $1 AND scope_key = $2
         FOR UPDATE",
    )
    .bind(&org_id.0)
    .bind(key)
    .fetch_all(&mut *connection)
    .await
    .map_err(sqlx_err)?;

    rows.iter()
        .map(|row| {
            Ok((
                row.try_get::<String, _>("path").map_err(sqlx_err)?,
                Held {
                    size: row.try_get::<i64, _>("size_bytes").map_err(sqlx_err)? as usize,
                    hash: row.try_get("content_hash").map_err(sqlx_err)?,
                },
            ))
        })
        .collect()
}

fn check_expect(path: &str, expect: &Expect, held: Option<&Held>) -> Result<()> {
    match (expect, held) {
        (Expect::Any, _) | (Expect::Absent, None) => Ok(()),
        (Expect::Absent, Some(_)) => Err(Error::conflict(format!("`{path}` already exists"))),
        (Expect::Hash(hash), Some(held)) if held.hash == *hash => Ok(()),
        (Expect::Hash(_), Some(_)) => Err(Error::conflict(format!(
            "`{path}` changed since it was read; read it again"
        ))),
        (Expect::Hash(_), None) => Err(Error::conflict(format!(
            "`{path}` is no longer there; it was deleted or moved since it was read"
        ))),
    }
}

/// Writes the content of a file, creating the row or replacing it.
#[allow(clippy::too_many_arguments)]
async fn upsert(
    connection: &mut PgConnection,
    org_id: &Id,
    scope: &Scope,
    path: &str,
    content: &str,
    hash: &str,
    actor: &Id,
    now: TimestampMicros,
) -> Result<()> {
    let (kind, team_id) = knowledge_scope(scope)?;

    sqlx::query(
        "INSERT INTO agent_knowledge_files
            (org_id, scope, team_id, scope_key, path, content, size_bytes, content_hash, outline,
             created_by, updated_by, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $10, $11, $11)
         ON CONFLICT (org_id, scope_key, path) DO UPDATE SET
            content = EXCLUDED.content, size_bytes = EXCLUDED.size_bytes,
            content_hash = EXCLUDED.content_hash, outline = EXCLUDED.outline,
            updated_by = EXCLUDED.updated_by, updated_at = EXCLUDED.updated_at",
    )
    .bind(&org_id.0)
    .bind(kind)
    .bind(team_id)
    .bind(scope.key())
    .bind(path)
    .bind(content)
    .bind(content.len() as i64)
    .bind(hash)
    .bind(Json(outline(content)))
    .bind(&actor.0)
    .bind(now)
    .execute(&mut *connection)
    .await
    .map_err(sqlx_err)?;

    Ok(())
}

/// `restored` marks every change as a restore instead of a creation or an update.
pub(super) async fn put(
    pool: &PgPool,
    org_id: &Id,
    scope: &Scope,
    files: &[KnowledgeWrite],
    author: &KnowledgeAuthor,
    restored: bool,
) -> Result<()> {
    knowledge_scope(scope)?;
    let mut normalized = Vec::with_capacity(files.len());

    for file in files {
        check_content(&file.content)?;
        normalized.push((normalize_path(&file.path)?, file));
    }

    let now = TimestampMicros::now();
    let key = scope.key();
    let mut tx = sqlx::begin(pool).await.map_err(sqlx_err)?;
    let mut held = lock(&mut tx, org_id, &key).await?;

    for (path, file) in &normalized {
        check_expect(path, &file.expect, held.get(path))?;
    }

    let mut sizes = held
        .iter()
        .map(|(path, held)| (path.clone(), held.size))
        .collect::<HashMap<_, _>>();

    for (path, file) in &normalized {
        sizes.insert(path.clone(), file.content.len());
    }

    check_quota(sizes.len(), sizes.values().sum())?;

    for (path, file) in normalized {
        let hash = content_hash(&file.content);

        let action = match held.get(&path) {
            Some(before) if before.hash == hash => continue,
            _ if restored => RevisionAction::Restored,
            Some(_) => RevisionAction::Updated,
            None => RevisionAction::Created,
        };

        upsert(
            &mut tx,
            org_id,
            scope,
            &path,
            &file.content,
            &hash,
            &author.user,
            now,
        )
        .await?;

        let change = revisions::Change {
            path: &path,
            action,
            content: &file.content,
            hash: &hash,
            previous_path: None,
        };

        revisions::record(&mut tx, org_id, &key, &change, author, now).await?;

        held.insert(
            path,
            Held {
                size: file.content.len(),
                hash,
            },
        );
    }

    revisions::trim(&mut tx, org_id, &key, now).await?;
    tx.commit().await.map_err(sqlx_err)?;
    Ok(())
}

pub(super) async fn delete(
    pool: &PgPool,
    org_id: &Id,
    scope: &Scope,
    path: &str,
    author: &KnowledgeAuthor,
) -> Result<Vec<String>> {
    knowledge_scope(scope)?;
    let path = normalize_path(path)?;
    let key = scope.key();
    let now = TimestampMicros::now();
    let mut tx = sqlx::begin(pool).await.map_err(sqlx_err)?;

    let rows = sqlx::query(
        "DELETE FROM agent_knowledge_files
         WHERE org_id = $1 AND scope_key = $2 AND (path = $3 OR path LIKE $4)
         RETURNING path, content, content_hash",
    )
    .bind(&org_id.0)
    .bind(&key)
    .bind(&path)
    .bind(format!(
        "{}/%",
        path.replace('%', "\\%").replace('_', "\\_")
    ))
    .fetch_all(&mut *tx)
    .await
    .map_err(sqlx_err)?;

    let mut deleted = Vec::with_capacity(rows.len());

    for row in rows {
        let path: String = row.try_get("path").map_err(sqlx_err)?;
        let content: String = row.try_get("content").map_err(sqlx_err)?;
        let hash: String = row.try_get("content_hash").map_err(sqlx_err)?;

        let change = revisions::Change {
            path: &path,
            action: RevisionAction::Deleted,
            content: &content,
            hash: &hash,
            previous_path: None,
        };

        revisions::record(&mut tx, org_id, &key, &change, author, now).await?;
        deleted.push(path);
    }

    revisions::trim(&mut tx, org_id, &key, now).await?;
    tx.commit().await.map_err(sqlx_err)?;

    deleted.sort();
    Ok(deleted)
}

pub(super) async fn rename(
    pool: &PgPool,
    org_id: &Id,
    scope: &Scope,
    from: &str,
    to: &str,
    author: &KnowledgeAuthor,
) -> Result<Vec<String>> {
    knowledge_scope(scope)?;
    let (from, to) = (normalize_path(from)?, normalize_path(to)?);

    if from == to {
        return Ok(Vec::new());
    }

    let key = scope.key();
    let now = TimestampMicros::now();
    let mut tx = sqlx::begin(pool).await.map_err(sqlx_err)?;
    let held = lock(&mut tx, org_id, &key).await?;

    if !held.contains_key(&from) {
        return Err(Error::not_found(format!(
            "knowledge file `{from}` not found"
        )));
    }

    if held.contains_key(&to) {
        return Err(Error::conflict(format!("`{to}` already exists")));
    }

    let moved = sqlx::query(
        "UPDATE agent_knowledge_files SET path = $4, updated_by = $5, updated_at = $6
         WHERE org_id = $1 AND scope_key = $2 AND path = $3
         RETURNING content, content_hash",
    )
    .bind(&org_id.0)
    .bind(&key)
    .bind(&from)
    .bind(&to)
    .bind(&author.user.0)
    .bind(now)
    .fetch_one(&mut *tx)
    .await
    .map_err(|error| {
        if is_unique_violation(&error) {
            Error::conflict(format!("`{to}` already exists"))
        } else {
            sqlx_err(error)
        }
    })?;

    revisions::follow(&mut tx, org_id, &key, &from, &to).await?;

    let content: String = moved.try_get("content").map_err(sqlx_err)?;
    let hash: String = moved.try_get("content_hash").map_err(sqlx_err)?;

    let change = revisions::Change {
        path: &to,
        action: RevisionAction::Renamed,
        content: &content,
        hash: &hash,
        previous_path: Some(&from),
    };

    revisions::record(&mut tx, org_id, &key, &change, author, now).await?;

    let relinked = relink_others(&mut tx, org_id, scope, &from, &to, author, now).await?;

    revisions::trim(&mut tx, org_id, &key, now).await?;
    tx.commit().await.map_err(sqlx_err)?;
    Ok(relinked)
}

/// Rewrites `@from` into `@to` in the other files of the base. A file the rewrite would take
/// past the size limit is left as it is.
async fn relink_others(
    connection: &mut PgConnection,
    org_id: &Id,
    scope: &Scope,
    from: &str,
    to: &str,
    author: &KnowledgeAuthor,
    now: TimestampMicros,
) -> Result<Vec<String>> {
    let key = scope.key();

    let rows = sqlx::query(
        "SELECT path, content FROM agent_knowledge_files
         WHERE org_id = $1 AND scope_key = $2 AND path <> $3 AND strpos(content, $4) > 0
         ORDER BY path",
    )
    .bind(&org_id.0)
    .bind(&key)
    .bind(to)
    .bind(format!("@{from}"))
    .fetch_all(&mut *connection)
    .await
    .map_err(sqlx_err)?;

    let mut relinked = Vec::new();

    for row in rows {
        let path: String = row.try_get("path").map_err(sqlx_err)?;
        let content: String = row.try_get("content").map_err(sqlx_err)?;

        let Some(rewritten) = relink(&content, from, to).filter(|text| check_content(text).is_ok())
        else {
            continue;
        };

        let hash = content_hash(&rewritten);

        upsert(
            &mut *connection,
            org_id,
            scope,
            &path,
            &rewritten,
            &hash,
            &author.user,
            now,
        )
        .await?;

        let change = revisions::Change {
            path: &path,
            action: RevisionAction::Updated,
            content: &rewritten,
            hash: &hash,
            previous_path: None,
        };

        revisions::record(&mut *connection, org_id, &key, &change, author, now).await?;
        relinked.push(path);
    }

    Ok(relinked)
}
