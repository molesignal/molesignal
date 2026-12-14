// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! 内部复盘：复盘与改进项，以及一个人名下还没做完的改进项。

use std::collections::BTreeMap;

use async_trait::async_trait;
use domain::alerting::postmortem::{
    ActionItem, ActionItemStatus, OwnedActionItem, Postmortem, PostmortemRepository,
    PostmortemStatus, PostmortemSummary,
};
use kernel::{Error, Result, ids::Id, time::TimestampMicros};
use sqlx::{Row, types::Json};

use super::{PgIncidentResponseRepository, at, opt_at, opt_id, sqlx_err};
use crate::is_unique_violation;

const POSTMORTEM_COLS: &str =
    "p.id, p.org_id, p.incident_id, p.title, p.status, p.body, p.owner_id,
     p.reviewer_ids, p.created_by, p.created_at, p.updated_at, p.published_at";

const ACTION_COLS: &str = "id, org_id, postmortem_id, incident_id, title, owner_id, due_at,
     status, ticket_id, ticket_key, ticket_url, created_at, updated_at";

fn row_to_postmortem(row: &sqlx::postgres::PgRow) -> Result<Postmortem> {
    let status: String = row.try_get("status").map_err(sqlx_err)?;
    let Json(reviewer_ids): Json<Vec<Id>> = row.try_get("reviewer_ids").map_err(sqlx_err)?;

    Ok(Postmortem {
        id: Id(row.try_get("id").map_err(sqlx_err)?),
        org_id: Id(row.try_get("org_id").map_err(sqlx_err)?),
        incident_id: Id(row.try_get("incident_id").map_err(sqlx_err)?),
        title: row.try_get("title").map_err(sqlx_err)?,
        status: PostmortemStatus::parse(&status),
        body: row.try_get("body").map_err(sqlx_err)?,
        owner_id: opt_id(row, "owner_id")?,
        reviewer_ids,
        created_by: opt_id(row, "created_by")?,
        created_at: at(row, "created_at")?,
        updated_at: at(row, "updated_at")?,
        published_at: opt_at(row, "published_at")?,
    })
}

fn row_to_action(row: &sqlx::postgres::PgRow) -> Result<ActionItem> {
    let status: String = row.try_get("status").map_err(sqlx_err)?;

    Ok(ActionItem {
        id: Id(row.try_get("id").map_err(sqlx_err)?),
        org_id: Id(row.try_get("org_id").map_err(sqlx_err)?),
        postmortem_id: Id(row.try_get("postmortem_id").map_err(sqlx_err)?),
        incident_id: Id(row.try_get("incident_id").map_err(sqlx_err)?),
        title: row.try_get("title").map_err(sqlx_err)?,
        owner_id: opt_id(row, "owner_id")?,
        due_at: opt_at(row, "due_at")?,
        status: if status == "done" {
            ActionItemStatus::Done
        } else {
            ActionItemStatus::Open
        },
        ticket_id: opt_id(row, "ticket_id")?,
        ticket_key: row.try_get("ticket_key").map_err(sqlx_err)?,
        ticket_url: row.try_get("ticket_url").map_err(sqlx_err)?,
        created_at: at(row, "created_at")?,
        updated_at: at(row, "updated_at")?,
    })
}

#[async_trait]
impl PostmortemRepository for PgIncidentResponseRepository {
    async fn list(&self, org_id: &Id, now: TimestampMicros) -> Result<Vec<PostmortemSummary>> {
        let rows = sqlx::query(&format!(
            "SELECT {POSTMORTEM_COLS},
                    COALESCE(i.summary, '') AS incident_summary,
                    COUNT(a.id) FILTER (WHERE a.status = 'open') AS open_actions,
                    COUNT(a.id) FILTER (WHERE a.status = 'open' AND a.due_at < $2)
                        AS overdue_actions
               FROM incident_postmortems p
               LEFT JOIN incidents i ON i.id = p.incident_id
               LEFT JOIN postmortem_action_items a ON a.postmortem_id = p.id
              WHERE p.org_id = $1
              GROUP BY p.id, i.summary
              ORDER BY p.created_at DESC
              LIMIT 200"
        ))
        .bind(&org_id.0)
        .bind(now)
        .fetch_all(&self.pool)
        .await
        .map_err(sqlx_err)?;

        rows.iter()
            .map(|row| {
                Ok(PostmortemSummary {
                    postmortem: row_to_postmortem(row)?,
                    incident_summary: row.try_get("incident_summary").map_err(sqlx_err)?,
                    open_actions: row.try_get("open_actions").map_err(sqlx_err)?,
                    overdue_actions: row.try_get("overdue_actions").map_err(sqlx_err)?,
                })
            })
            .collect()
    }

    async fn get(&self, org_id: &Id, id: &Id) -> Result<Option<Postmortem>> {
        sqlx::query(&format!(
            "SELECT {POSTMORTEM_COLS} FROM incident_postmortems p WHERE p.org_id = $1 AND p.id = $2"
        ))
        .bind(&org_id.0)
        .bind(&id.0)
        .fetch_optional(&self.pool)
        .await
        .map_err(sqlx_err)?
        .as_ref()
        .map(row_to_postmortem)
        .transpose()
    }

    async fn for_incident(&self, org_id: &Id, incident_id: &Id) -> Result<Option<Postmortem>> {
        sqlx::query(&format!(
            "SELECT {POSTMORTEM_COLS} FROM incident_postmortems p
              WHERE p.org_id = $1 AND p.incident_id = $2"
        ))
        .bind(&org_id.0)
        .bind(&incident_id.0)
        .fetch_optional(&self.pool)
        .await
        .map_err(sqlx_err)?
        .as_ref()
        .map(row_to_postmortem)
        .transpose()
    }

    async fn save(&self, postmortem: Postmortem) -> Result<Postmortem> {
        sqlx::query(
            "INSERT INTO incident_postmortems
                (id, org_id, incident_id, title, status, body, owner_id, reviewer_ids, created_by,
                 created_at, updated_at, published_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
             ON CONFLICT (id) DO UPDATE
             SET title = EXCLUDED.title, status = EXCLUDED.status, body = EXCLUDED.body,
                 owner_id = EXCLUDED.owner_id, reviewer_ids = EXCLUDED.reviewer_ids,
                 updated_at = EXCLUDED.updated_at,
                 published_at = EXCLUDED.published_at
             WHERE incident_postmortems.org_id = EXCLUDED.org_id",
        )
        .bind(&postmortem.id.0)
        .bind(&postmortem.org_id.0)
        .bind(&postmortem.incident_id.0)
        .bind(&postmortem.title)
        .bind(postmortem.status.as_str())
        .bind(&postmortem.body)
        .bind(postmortem.owner_id.as_ref().map(|id| &id.0))
        .bind(Json(&postmortem.reviewer_ids))
        .bind(postmortem.created_by.as_ref().map(|id| &id.0))
        .bind(postmortem.created_at)
        .bind(postmortem.updated_at)
        .bind(postmortem.published_at)
        .execute(&self.pool)
        .await
        .map_err(|error| {
            if is_unique_violation(&error) {
                Error::conflict("this incident already has a postmortem")
            } else {
                sqlx_err(error)
            }
        })?;

        Ok(postmortem)
    }

    async fn list_actions(&self, org_id: &Id, postmortem_id: &Id) -> Result<Vec<ActionItem>> {
        let rows = sqlx::query(&format!(
            "SELECT {ACTION_COLS} FROM postmortem_action_items
              WHERE org_id = $1 AND postmortem_id = $2
              ORDER BY created_at"
        ))
        .bind(&org_id.0)
        .bind(&postmortem_id.0)
        .fetch_all(&self.pool)
        .await
        .map_err(sqlx_err)?;

        rows.iter().map(row_to_action).collect()
    }

    async fn get_action(&self, org_id: &Id, id: &Id) -> Result<Option<ActionItem>> {
        sqlx::query(&format!(
            "SELECT {ACTION_COLS} FROM postmortem_action_items WHERE org_id = $1 AND id = $2"
        ))
        .bind(&org_id.0)
        .bind(&id.0)
        .fetch_optional(&self.pool)
        .await
        .map_err(sqlx_err)?
        .as_ref()
        .map(row_to_action)
        .transpose()
    }

    async fn save_action(&self, item: ActionItem) -> Result<ActionItem> {
        sqlx::query(
            "INSERT INTO postmortem_action_items
                (id, org_id, postmortem_id, incident_id, title, owner_id, due_at, status,
                 ticket_id, ticket_key, ticket_url, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
             ON CONFLICT (id) DO UPDATE
             SET title = EXCLUDED.title, owner_id = EXCLUDED.owner_id,
                 due_at = EXCLUDED.due_at, status = EXCLUDED.status,
                 ticket_id = EXCLUDED.ticket_id, ticket_key = EXCLUDED.ticket_key,
                 ticket_url = EXCLUDED.ticket_url, updated_at = EXCLUDED.updated_at
             WHERE postmortem_action_items.org_id = EXCLUDED.org_id",
        )
        .bind(&item.id.0)
        .bind(&item.org_id.0)
        .bind(&item.postmortem_id.0)
        .bind(&item.incident_id.0)
        .bind(&item.title)
        .bind(item.owner_id.as_ref().map(|id| &id.0))
        .bind(item.due_at)
        .bind(match item.status {
            ActionItemStatus::Open => "open",
            ActionItemStatus::Done => "done",
        })
        .bind(item.ticket_id.as_ref().map(|id| &id.0))
        .bind(&item.ticket_key)
        .bind(&item.ticket_url)
        .bind(item.created_at)
        .bind(item.updated_at)
        .execute(&self.pool)
        .await
        .map_err(sqlx_err)?;

        Ok(item)
    }

    async fn delete_action(&self, org_id: &Id, postmortem_id: &Id, id: &Id) -> Result<bool> {
        let deleted = sqlx::query(
            "DELETE FROM postmortem_action_items WHERE org_id = $1 AND postmortem_id = $2 AND id = $3",
        )
        .bind(&org_id.0)
        .bind(&postmortem_id.0)
        .bind(&id.0)
        .execute(&self.pool)
        .await
        .map_err(sqlx_err)?
        .rows_affected();

        Ok(deleted > 0)
    }

    async fn open_actions_owned_by(
        &self,
        org_id: &Id,
        owner_id: &Id,
        limit: i64,
    ) -> Result<Vec<OwnedActionItem>> {
        let rows = sqlx::query(&format!(
            "SELECT {ACTION_COLS} FROM postmortem_action_items
              WHERE org_id = $1 AND owner_id = $2 AND status = 'open'
              ORDER BY due_at NULLS LAST, created_at
              LIMIT $3"
        ))
        .bind(&org_id.0)
        .bind(&owner_id.0)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(sqlx_err)?;

        let items = rows.iter().map(row_to_action).collect::<Result<Vec<_>>>()?;

        let postmortem_ids = items
            .iter()
            .map(|item| item.postmortem_id.0.clone())
            .collect::<Vec<_>>();

        let titles = sqlx::query(
            "SELECT id, title FROM incident_postmortems WHERE org_id = $1 AND id = ANY($2::TEXT[])",
        )
        .bind(&org_id.0)
        .bind(&postmortem_ids)
        .fetch_all(&self.pool)
        .await
        .map_err(sqlx_err)?
        .iter()
        .map(|row| {
            Ok((
                row.try_get("id").map_err(sqlx_err)?,
                row.try_get("title").map_err(sqlx_err)?,
            ))
        })
        .collect::<Result<BTreeMap<String, String>>>()?;

        Ok(items
            .into_iter()
            .map(|item| OwnedActionItem {
                postmortem_title: titles
                    .get(&item.postmortem_id.0)
                    .cloned()
                    .unwrap_or_default(),
                item,
            })
            .collect())
    }
}
