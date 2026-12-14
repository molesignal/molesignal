// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! `agent_knowledge_files` and `agent_knowledge_revisions`: the knowledge files of the
//! organization and of each team, and the history of every change. The quota (number of files,
//! total size) is checked inside the writing transaction against the result after the write;
//! concurrent writes to the same base queue by locking the base's existing rows.

use std::collections::BTreeMap;

use agent::{
    knowledge::{
        ENTRY_FILE, KnowledgeAuthor, KnowledgeBase, KnowledgeFile, KnowledgeFileMeta, KnowledgeHit,
        KnowledgeRevision, KnowledgeStore, KnowledgeWrite, health,
        search::{query_words, search_file},
    },
    scope::Scope,
};
use async_trait::async_trait;
use kernel::{Error, Result, ids::Id, time::TimestampMicros};
use sqlx::{PgPool, Row, postgres::PgRow, types::Json};

use crate::sqlx_err;

mod revisions;
mod write;

/// Search reads at most this many files at once.
const SEARCH_FILES: i64 = 1_000;

pub struct PgKnowledgeStore {
    pool: PgPool,
}

impl PgKnowledgeStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn knowledge_scope(scope: &Scope) -> Result<(&'static str, Option<&str>)> {
    match scope {
        Scope::Org => Ok(("org", None)),
        Scope::Team { team_id } => Ok(("team", Some(team_id.0.as_str()))),
        Scope::Personal { .. } => Err(Error::invalid(
            "knowledge belongs to the organization or a team",
        )),
    }
}

fn row_scope(row: &PgRow) -> Result<Scope> {
    let kind: String = row.try_get("scope").map_err(sqlx_err)?;
    let team_id: Option<String> = row.try_get("team_id").map_err(sqlx_err)?;

    Scope::from_parts(&kind, team_id.as_deref(), None)
}

fn file_row(row: PgRow) -> Result<KnowledgeFile> {
    Ok(KnowledgeFile {
        scope: row_scope(&row)?,
        org_id: Id(row.try_get("org_id").map_err(sqlx_err)?),
        path: row.try_get("path").map_err(sqlx_err)?,
        content: row.try_get("content").map_err(sqlx_err)?,
        size_bytes: row.try_get("size_bytes").map_err(sqlx_err)?,
        content_hash: row.try_get("content_hash").map_err(sqlx_err)?,
        outline: row.try_get::<Json<_>, _>("outline").map_err(sqlx_err)?.0,
        created_by: Id(row.try_get("created_by").map_err(sqlx_err)?),
        updated_by: Id(row.try_get("updated_by").map_err(sqlx_err)?),
        created_at: row
            .try_get::<TimestampMicros, _>("created_at")
            .map_err(sqlx_err)?,
        updated_at: row
            .try_get::<TimestampMicros, _>("updated_at")
            .map_err(sqlx_err)?,
    })
}

fn meta_row(row: &PgRow) -> Result<KnowledgeFileMeta> {
    Ok(KnowledgeFileMeta {
        path: row.try_get("path").map_err(sqlx_err)?,
        size_bytes: row.try_get("size_bytes").map_err(sqlx_err)?,
        outline: row.try_get::<Json<_>, _>("outline").map_err(sqlx_err)?.0,
        updated_by: Id(row.try_get("updated_by").map_err(sqlx_err)?),
        updated_at: row
            .try_get::<TimestampMicros, _>("updated_at")
            .map_err(sqlx_err)?,
    })
}

#[async_trait]
impl KnowledgeStore for PgKnowledgeStore {
    async fn bases(&self, org_id: &Id) -> Result<Vec<KnowledgeBase>> {
        let rows = sqlx::query(
            "SELECT scope, team_id, scope_key, path, size_bytes, outline, updated_by, updated_at
             FROM agent_knowledge_files
             WHERE org_id = $1
             ORDER BY scope_key, path",
        )
        .bind(&org_id.0)
        .fetch_all(&self.pool)
        .await
        .map_err(sqlx_err)?;

        let mut grouped: BTreeMap<String, (Scope, Vec<KnowledgeFileMeta>)> = BTreeMap::new();

        for row in &rows {
            let key: String = row.try_get("scope_key").map_err(sqlx_err)?;
            let meta = meta_row(row)?;

            match grouped.get_mut(&key) {
                Some((_, files)) => files.push(meta),
                None => {
                    grouped.insert(key, (row_scope(row)?, vec![meta]));
                }
            }
        }

        let now = TimestampMicros::now();

        Ok(grouped
            .into_values()
            .map(|(scope, files)| KnowledgeBase {
                scope,
                files: files.len() as i64,
                bytes: files.iter().map(|file| file.size_bytes).sum(),
                entry_updated_at: files
                    .iter()
                    .find(|file| file.path == ENTRY_FILE)
                    .map(|file| file.updated_at),
                findings: health::check(&files, now).len() as i64,
                updated_at: files.iter().map(|file| file.updated_at).max(),
            })
            .collect())
    }

    async fn list(&self, org_id: &Id, scope: &Scope) -> Result<Vec<KnowledgeFileMeta>> {
        knowledge_scope(scope)?;

        let rows = sqlx::query(
            "SELECT path, size_bytes, outline, updated_by, updated_at FROM agent_knowledge_files
             WHERE org_id = $1 AND scope_key = $2
             ORDER BY path",
        )
        .bind(&org_id.0)
        .bind(scope.key())
        .fetch_all(&self.pool)
        .await
        .map_err(sqlx_err)?;

        rows.iter().map(meta_row).collect()
    }

    async fn get(&self, org_id: &Id, scope: &Scope, path: &str) -> Result<Option<KnowledgeFile>> {
        knowledge_scope(scope)?;
        let path = agent::knowledge::normalize_path(path)?;

        sqlx::query(
            "SELECT * FROM agent_knowledge_files
             WHERE org_id = $1 AND scope_key = $2 AND path = $3",
        )
        .bind(&org_id.0)
        .bind(scope.key())
        .bind(&path)
        .fetch_optional(&self.pool)
        .await
        .map_err(sqlx_err)?
        .map(file_row)
        .transpose()
    }

    async fn put(
        &self,
        org_id: &Id,
        scope: &Scope,
        files: &[KnowledgeWrite],
        author: &KnowledgeAuthor,
    ) -> Result<()> {
        write::put(&self.pool, org_id, scope, files, author, false).await
    }

    async fn delete(
        &self,
        org_id: &Id,
        scope: &Scope,
        path: &str,
        author: &KnowledgeAuthor,
    ) -> Result<Vec<String>> {
        write::delete(&self.pool, org_id, scope, path, author).await
    }

    async fn rename(
        &self,
        org_id: &Id,
        scope: &Scope,
        from: &str,
        to: &str,
        author: &KnowledgeAuthor,
    ) -> Result<Vec<String>> {
        write::rename(&self.pool, org_id, scope, from, to, author).await
    }

    async fn search(
        &self,
        org_id: &Id,
        scopes: &[Scope],
        query: &str,
        limit: usize,
    ) -> Result<Vec<KnowledgeHit>> {
        let keys = scopes.iter().map(Scope::key).collect::<Vec<_>>();
        let words = query_words(query);

        if keys.is_empty() || words.is_empty() {
            return Ok(Vec::new());
        }

        // Files that hold every word somewhere, then the sections that hold them all.
        let rows = sqlx::query(
            "SELECT * FROM agent_knowledge_files
             WHERE org_id = $1 AND scope_key = ANY($2)
               AND NOT EXISTS (
                   SELECT 1 FROM unnest($3::text[]) AS word
                   WHERE strpos(lower(path || E'\\n' || content), word) = 0
               )
             ORDER BY scope_key, path
             LIMIT $4",
        )
        .bind(&org_id.0)
        .bind(&keys)
        .bind(&words)
        .bind(SEARCH_FILES)
        .fetch_all(&self.pool)
        .await
        .map_err(sqlx_err)?;

        let mut hits = Vec::new();

        for row in rows {
            let file = file_row(row)?;

            hits.extend(
                search_file(&file.path, &file.content, &words)
                    .into_iter()
                    .map(|found| KnowledgeHit {
                        scope: file.scope.clone(),
                        path: file.path.clone(),
                        line: found.line,
                        text: found.text,
                        heading: found.heading,
                        before: found.before,
                        after: found.after,
                        score: found.score,
                    }),
            );
        }

        // Stable: equal scores keep the order of base, path and line.
        hits.sort_by_key(|hit| std::cmp::Reverse(hit.score));
        hits.truncate(limit);

        Ok(hits)
    }

    async fn history(
        &self,
        org_id: &Id,
        scope: &Scope,
        path: &str,
    ) -> Result<Vec<KnowledgeRevision>> {
        revisions::history(&self.pool, org_id, scope, path).await
    }

    async fn revision(
        &self,
        org_id: &Id,
        scope: &Scope,
        id: &Id,
    ) -> Result<Option<KnowledgeRevision>> {
        revisions::revision(&self.pool, org_id, scope, id).await
    }

    async fn deleted(&self, org_id: &Id, scope: &Scope) -> Result<Vec<KnowledgeRevision>> {
        revisions::deleted(&self.pool, org_id, scope).await
    }

    async fn restore(
        &self,
        org_id: &Id,
        scope: &Scope,
        id: &Id,
        author: &KnowledgeAuthor,
    ) -> Result<String> {
        let revision = revisions::revision(&self.pool, org_id, scope, id)
            .await?
            .ok_or_else(|| Error::not_found("knowledge revision not found"))?;

        let content = revision.content.unwrap_or_default();
        let files = [KnowledgeWrite::any(revision.path.clone(), content)];

        write::put(&self.pool, org_id, scope, &files, author, true).await?;
        Ok(revision.path)
    }
}
