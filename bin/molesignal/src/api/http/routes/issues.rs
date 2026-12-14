// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! 问题：APM 错误、RUM 错误与日志巡检结论汇在一起。每个来源按调用者能读的列：APM 要
//! `apm.errors.read`，RUM 要 `rum.issues.read`，巡检要 `inspections.read`。
//!
//! - `GET /incidents/issues?kind=&status=&assignee=&since=&limit=`：`status` 默认 `unresolved`；`assignee` 是
//!   `me`、`none` 或用户 ID，空着不限；`since` 是微秒，只要那之后还出现过的。
//! - `PATCH /incidents/issues/log_inspection/{id}`：改巡检结论的状态或负责人（要 `inspections.manage`）。APM 与
//!   RUM 的改法不变：`PUT /apm/errors/{fingerprint}/issue`、`PATCH /rum/issues/{id}`。
//! - `GET/POST /incidents/issues/{kind}/{id}/tickets`：为一项建的工单，建一张（要 `incidents.tickets.create`，
//!   也要能读这个来源）。

use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    routing::{get, patch},
};
use domain::{
    iam::{IamContext, permission},
    issue::{
        InspectionIssueChange, IssueHolder, IssueKind, IssueQuery, IssueStatus, IssueStatusFilter,
    },
};
use kernel::{Error, Result, ids::Id, time::TimestampMicros};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::{AppState, http::routes::activity_audit};

/// 不说要几个时列几个。
const DEFAULT_LIMIT: i64 = 100;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/incidents/issues", get(list))
        .route(
            "/incidents/issues/log_inspection/{id}",
            patch(update_inspection),
        )
        .route(
            "/incidents/issues/{kind}/{id}/tickets",
            get(list_tickets).post(create_ticket),
        )
}

/// 读这个来源要的权限。
const fn read_permission(kind: IssueKind) -> &'static str {
    match kind {
        IssueKind::ApmError => "apm.errors.read",
        IssueKind::RumError => "rum.issues.read",
        IssueKind::LogInspection => "inspections.read",
    }
}

fn readable(ctx: &IamContext, kind: IssueKind) -> Result<()> {
    if ctx.has_permission(read_permission(kind)) {
        Ok(())
    } else {
        Err(Error::forbidden(format!(
            "reading {} issues needs {}",
            kind.as_str(),
            read_permission(kind)
        )))
    }
}

#[derive(Debug, Default, Deserialize)]
struct ListParams {
    /// 逗号分隔的来源；空着是能读的全部。
    kind: Option<String>,
    status: Option<String>,
    assignee: Option<String>,
    since: Option<i64>,
    limit: Option<i64>,
}

#[permission(any("apm.errors.read", "rum.issues.read", "inspections.read"))]
async fn list(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Query(params): Query<ListParams>,
) -> Result<Json<Value>> {
    let asked = match params
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|kind| !kind.is_empty())
    {
        Some(kinds) => kinds
            .split(',')
            .map(|kind| IssueKind::parse(kind.trim()))
            .collect::<Result<Vec<_>>>()?,
        None => IssueKind::ALL.to_vec(),
    };

    // 点名要的来源读不了时说出来；没点名时只列能读的。
    if params.kind.is_some() {
        for kind in &asked {
            readable(&ctx, *kind)?;
        }
    }

    let query = IssueQuery {
        kinds: asked
            .into_iter()
            .filter(|kind| ctx.has_permission(read_permission(*kind)))
            .collect(),
        status: IssueStatusFilter::parse(params.status.as_deref())?,
        assignee: IssueHolder::parse(params.assignee.as_deref(), &ctx.user_id),
        seen_since: params.since.map(TimestampMicros),
        limit: params.limit.unwrap_or(DEFAULT_LIMIT),
    };

    let issues = state.alerting.issues.list(&ctx.org_id, &query).await?;

    Ok(Json(json!({ "issues": issues })))
}

/// 改巡检结论：没写的不变；`assigneeId` 写 `null` 是交出去。
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct InspectionChange {
    status: Option<IssueStatus>,
    #[serde(default, deserialize_with = "present")]
    assignee_id: Option<Option<Id>>,
}

/// 写了（哪怕是 `null`）就是 `Some`。
fn present<'de, D>(deserializer: D) -> std::result::Result<Option<Option<Id>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<Id>::deserialize(deserializer).map(Some)
}

#[permission("inspections.manage")]
async fn update_inspection(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Path(id): Path<String>,
    Json(change): Json<InspectionChange>,
) -> Result<Json<Value>> {
    let change = InspectionIssueChange {
        status: change.status,
        assignee: change.assignee_id,
    };

    let issue = state
        .alerting
        .issues
        .update_inspection(
            &ctx.org_id,
            &Id::from_string(&id),
            &change,
            ctx.principal_id(),
        )
        .await?;

    activity_audit::record(
        &state,
        &ctx,
        "issue.updated",
        "log_inspection",
        &id,
        json!({ "status": issue.status, "assigneeId": issue.assignee_id }),
    )
    .await;

    Ok(Json(serde_json::to_value(issue).unwrap_or(Value::Null)))
}

#[permission(any("apm.errors.read", "rum.issues.read", "inspections.read"))]
async fn list_tickets(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Path((kind, id)): Path<(String, String)>,
) -> Result<Json<Value>> {
    let kind = IssueKind::parse(&kind)?;
    readable(&ctx, kind)?;

    let tickets = state
        .alerting
        .issues
        .tickets(&ctx.org_id, kind, &id)
        .await?;

    Ok(Json(json!({ "tickets": tickets })))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TicketReq {
    connector_id: Id,
}

#[permission("incidents.tickets.create")]
async fn create_ticket(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Path((kind, id)): Path<(String, String)>,
    Json(req): Json<TicketReq>,
) -> Result<Json<Value>> {
    let kind = IssueKind::parse(&kind)?;
    readable(&ctx, kind)?;

    let ticket = state
        .alerting
        .issues
        .create_ticket(
            &ctx.org_id,
            kind,
            &id,
            &req.connector_id,
            ctx.principal_id(),
        )
        .await?;

    activity_audit::record(
        &state,
        &ctx,
        "issue.ticket_created",
        kind.as_str(),
        &id,
        json!({ "system": ticket.system, "key": ticket.external_key }),
    )
    .await;

    Ok(Json(serde_json::to_value(ticket).unwrap_or(Value::Null)))
}
