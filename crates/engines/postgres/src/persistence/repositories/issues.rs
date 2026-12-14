// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! 「问题」的三个来源，各查一次：APM 的错误组连同它的跟进（没有跟进的算待处理，已解决后又出现的算
//! 回归）、RUM 的 issue 连同应用名、日志巡检结论连同巡检名。状态与负责人的筛选在 SQL 里做，三边的
//! 结果由调用方按最近出现的时间合起来。

use async_trait::async_trait;
use domain::issue::{
    InspectionIssueChange, IssueHolder, IssueKind, IssueQuery, IssueRepository, IssueStatus,
    IssueStatusFilter, IssueSummary,
};
use kernel::{Result, ids::Id, time::TimestampMicros};
use sqlx::{PgPool, Row, postgres::PgRow};

use super::sqlx_err;

pub struct PgIssueRepository {
    pool: PgPool,
}

impl PgIssueRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

/// APM：错误组左连跟进，算出现在的状态。
const APM: &str = "SELECT g.fingerprint AS id,
         COALESCE(g.error_identity->>'errorType', '') AS title,
         COALESCE(g.representative_message, '') AS detail,
         g.service_name AS scope, g.environment AS scope_detail, g.service_namespace AS namespace,
         CASE WHEN i.status = 'resolved' AND g.last_seen_at > i.resolved_at THEN 'regressed'
              ELSE COALESCE(i.status, 'open') END AS status,
         i.assignee_id, i.team_id, g.first_seen_at, g.last_seen_at
    FROM apm_error_groups g
    LEFT JOIN apm_error_issues i ON i.org_id = g.org_id AND i.fingerprint = g.fingerprint
   WHERE g.org_id = $1 AND ($7::TEXT IS NULL OR g.fingerprint = $7)";

/// RUM：issue 连上应用名。
const RUM: &str = "SELECT r.id, r.error_type AS title, r.message AS detail,
         a.name AS scope, r.application_id AS scope_detail, NULL::VARCHAR AS namespace, r.status,
         r.assignee_id, r.team_id, r.first_seen_at, r.last_seen_at
    FROM rum_issues r
    JOIN rum_applications a ON a.org_id = r.org_id AND a.id = r.application_id
   WHERE r.org_id = $1 AND ($7::TEXT IS NULL OR r.id = $7)";

/// 巡检：结论连上巡检的名字与数据流。
const INSPECTION: &str = "SELECT i.inspection_id AS id, l.name AS title,
         COALESCE(i.summary, '') AS detail, l.stream AS scope, i.level AS scope_detail,
         NULL::VARCHAR AS namespace, i.status,
         i.assignee_id, NULL::VARCHAR AS team_id, i.opened_at AS first_seen_at,
         i.seen_at AS last_seen_at
    FROM log_inspection_issues i
    JOIN log_inspections l ON l.id = i.inspection_id
   WHERE i.org_id = $1 AND ($7::TEXT IS NULL OR i.inspection_id = $7)";

/// 各来源共用的筛选与排序；`$2` 状态，`$3`/`$4` 负责人，`$5` 出现时间，`$6` 条数。
const FILTER: &str = "
     AND status = ANY($2::TEXT[])
     AND ($3 = 'anyone' OR ($3 = 'nobody' AND assignee_id IS NULL) OR assignee_id = $4)
     AND ($5::TIMESTAMPTZ IS NULL OR last_seen_at >= $5)
   ORDER BY last_seen_at DESC
   LIMIT $6";

fn source(kind: IssueKind) -> String {
    let base = match kind {
        IssueKind::ApmError => APM,
        IssueKind::RumError => RUM,
        IssueKind::LogInspection => INSPECTION,
    };

    // 外面再包一层，三边的列名一样，筛选写一次。
    format!("SELECT * FROM ({base}) source WHERE TRUE {FILTER}")
}

fn holder(assignee: &IssueHolder) -> (&'static str, Option<&str>) {
    match assignee {
        IssueHolder::Anyone => ("anyone", None),
        IssueHolder::Nobody => ("nobody", None),
        IssueHolder::Is(id) => ("is", Some(id.0.as_str())),
    }
}

fn row_to_issue(kind: IssueKind, row: &PgRow) -> Result<IssueSummary> {
    let status: String = row.try_get("status").map_err(sqlx_err)?;
    let id = |column: &str| -> Result<Option<Id>> {
        Ok(row
            .try_get::<Option<String>, _>(column)
            .map_err(sqlx_err)?
            .map(Id))
    };

    Ok(IssueSummary {
        kind,
        id: row.try_get("id").map_err(sqlx_err)?,
        title: row.try_get("title").map_err(sqlx_err)?,
        detail: row.try_get("detail").map_err(sqlx_err)?,
        scope: row.try_get("scope").map_err(sqlx_err)?,
        scope_detail: row.try_get("scope_detail").map_err(sqlx_err)?,
        namespace: row.try_get("namespace").map_err(sqlx_err)?,
        status: IssueStatus::parse(&status).unwrap_or(IssueStatus::Open),
        assignee_id: id("assignee_id")?,
        team_id: id("team_id")?,
        first_seen_at: row
            .try_get::<TimestampMicros, _>("first_seen_at")
            .map_err(sqlx_err)?,
        last_seen_at: row
            .try_get::<TimestampMicros, _>("last_seen_at")
            .map_err(sqlx_err)?,
    })
}

impl PgIssueRepository {
    async fn fetch(
        &self,
        org_id: &Id,
        kind: IssueKind,
        query: &IssueQuery,
        id: Option<&str>,
    ) -> Result<Vec<IssueSummary>> {
        let (mode, assignee) = holder(&query.assignee);

        let rows = sqlx::query(&source(kind))
            .bind(&org_id.0)
            .bind(query.status.statuses())
            .bind(mode)
            .bind(assignee)
            .bind(query.seen_since)
            .bind(query.limit)
            .bind(id)
            .fetch_all(&self.pool)
            .await
            .map_err(sqlx_err)?;

        rows.iter().map(|row| row_to_issue(kind, row)).collect()
    }
}

#[async_trait]
impl IssueRepository for PgIssueRepository {
    async fn list(&self, org_id: &Id, query: &IssueQuery) -> Result<Vec<IssueSummary>> {
        let mut issues = Vec::new();

        for kind in &query.kinds {
            issues.extend(self.fetch(org_id, *kind, query, None).await?);
        }

        Ok(issues)
    }

    async fn get(&self, org_id: &Id, kind: IssueKind, id: &str) -> Result<Option<IssueSummary>> {
        let query = IssueQuery {
            kinds: vec![kind],
            status: IssueStatusFilter::All,
            assignee: IssueHolder::Anyone,
            seen_since: None,
            limit: 1,
        };

        Ok(self
            .fetch(org_id, kind, &query, Some(id))
            .await?
            .into_iter()
            .next())
    }

    async fn update_inspection_issue(
        &self,
        org_id: &Id,
        inspection_id: &Id,
        change: &InspectionIssueChange,
        by: &Id,
        at: TimestampMicros,
    ) -> Result<Option<IssueSummary>> {
        let (set_assignee, assignee) = match &change.assignee {
            Some(assignee) => (true, assignee.as_ref().map(|id| id.0.as_str())),
            None => (false, None),
        };

        // 改成已解决时记下时间，改成别的状态时清掉；状态没改时不动。
        let updated = sqlx::query(
            "UPDATE log_inspection_issues
                SET status = COALESCE($3, status),
                    assignee_id = CASE WHEN $4 THEN $5 ELSE assignee_id END,
                    resolved_at = CASE WHEN $3 = 'resolved' THEN $6
                                       WHEN $3 IS NOT NULL THEN NULL
                                       ELSE resolved_at END,
                    updated_by = $7, updated_at = $6
              WHERE org_id = $1 AND inspection_id = $2",
        )
        .bind(&org_id.0)
        .bind(&inspection_id.0)
        .bind(change.status.map(IssueStatus::as_str))
        .bind(set_assignee)
        .bind(assignee)
        .bind(at)
        .bind(&by.0)
        .execute(&self.pool)
        .await
        .map_err(sqlx_err)?
        .rows_affected();

        if updated == 0 {
            return Ok(None);
        }

        self.get(org_id, IssueKind::LogInspection, &inspection_id.0)
            .await
    }
}
