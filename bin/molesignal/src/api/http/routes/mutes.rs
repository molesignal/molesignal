// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! 告警屏蔽 mute 规则 CRUD（/alerts/mutes）。命中 matchers + 时间窗 active 时 dispatcher 暂停派发。

use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    routing::{get, post},
};
use domain::{
    alerting::{
        incident::IncidentStatus,
        mute::{INCIDENT_ID_MATCHER_LABEL, MuteRule, MuteWindow},
        semantic_group::{LabelMatcher, MatchOp},
    },
    federation::{CudAction, ResourceKind},
    iam::{IamContext, permission},
};
use kernel::{Error, Result, ids::Id, time::TimestampMicros};
use serde::Deserialize;
use serde_json::Value;

use crate::api::{
    AppState,
    http::federation::{delete_payload, emit_cud},
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/alerts/mutes", get(list).post(create))
        .route(
            "/alerts/mutes/{id}",
            get(get_one).put(update).delete(remove),
        )
        .route("/incidents/{id}/silence", post(silence_incident))
}

#[derive(Debug, Deserialize)]
struct WriteReq {
    name: String,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    matchers: Vec<LabelMatcher>,
    window: MuteWindow,
    #[serde(default)]
    comment: String,
}

fn default_true() -> bool {
    true
}

/// 规则本身，加上现在是否生效（`active`，不看是否启用）和下一次开始或结束的时刻（`next_change_at`）。
fn rule_view(rule: &MuteRule, now: TimestampMicros) -> Value {
    let mut body = serde_json::to_value(rule).unwrap_or(Value::Null);

    if let Some(fields) = body.as_object_mut() {
        fields.insert("active".into(), Value::Bool(rule.window.active(now)));
        fields.insert(
            "next_change_at".into(),
            serde_json::to_value(rule.window.next_change(now)).unwrap_or(Value::Null),
        );
    }

    body
}

const MINUTE: i64 = 60 * 1_000_000;
const DEFAULT_INCIDENT_SILENCE: i64 = 60 * MINUTE;
const MIN_INCIDENT_SILENCE: i64 = MINUTE;
const MAX_INCIDENT_SILENCE: i64 = 30 * 24 * 60 * MINUTE;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SilenceIncidentReq {
    /// How long the silence lasts, in microseconds.
    #[serde(default = "default_incident_silence")]
    duration: i64,
    #[serde(default)]
    comment: String,
}

fn default_incident_silence() -> i64 {
    DEFAULT_INCIDENT_SILENCE
}

#[permission("incidents.silence")]
async fn silence_incident(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Path(id): Path<String>,
    Json(req): Json<SilenceIncidentReq>,
) -> Result<Json<Value>> {
    if !(MIN_INCIDENT_SILENCE..=MAX_INCIDENT_SILENCE).contains(&req.duration) {
        return Err(Error::invalid(
            "duration must be between 1 minute and 30 days",
        ));
    }

    let incident = state
        .alerting
        .service
        .get_incident(&Id::from_string(id))
        .await?;

    if incident.org_id != ctx.org_id {
        return Err(Error::forbidden("incident belongs to another org"));
    }

    if !matches!(
        incident.status,
        IncidentStatus::Open | IncidentStatus::Acknowledged
    ) {
        return Err(Error::conflict("only active incidents can be silenced"));
    }

    let now = TimestampMicros::now();

    let rule = MuteRule {
        id: Id::new(),
        org_id: ctx.org_id.clone(),
        name: format!("incident-{}", incident.id.0),
        enabled: true,
        matchers: vec![LabelMatcher {
            label: INCIDENT_ID_MATCHER_LABEL.to_string(),
            op: MatchOp::Eq,
            value: incident.id.0.clone(),
        }],
        window: MuteWindow::Fixed {
            start: now,
            end: TimestampMicros(now.0.saturating_add(req.duration)),
        },
        comment: if req.comment.trim().is_empty() {
            format!("Silenced from incident: {}", incident.summary)
        } else {
            req.comment.trim().to_string()
        },
        created_by: Some(ctx.user_id.clone()),
        created_at: now,
        updated_at: now,
    };

    let saved = state.alerting.mute_rules.create(rule).await?;

    emit_cud(
        &state,
        &ctx.org_id,
        ResourceKind::MuteRule,
        CudAction::Created,
        &saved.id.0,
        &saved,
    )
    .await;

    Ok(Json(serde_json::to_value(saved).unwrap()))
}

#[permission("alerts.mutes.read")]
async fn list(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
) -> Result<Json<Value>> {
    let now = TimestampMicros::now();
    let rules = state.alerting.mute_rules.list(&ctx.org_id).await?;

    Ok(Json(Value::Array(
        rules.iter().map(|rule| rule_view(rule, now)).collect(),
    )))
}

#[permission("alerts.mutes.manage")]
async fn create(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Json(req): Json<WriteReq>,
) -> Result<Json<Value>> {
    if req.name.trim().is_empty() {
        return Err(Error::invalid("name cannot be empty"));
    }

    req.window.validate()?;

    if let Some(calendar) = req.window.calendar() {
        calendar.check(&ctx.org_id)?;
    }

    let now = TimestampMicros::now();

    let rule = MuteRule {
        id: Id::new(),
        org_id: ctx.org_id.clone(),
        name: req.name,
        enabled: req.enabled,
        matchers: req.matchers,
        window: req.window,
        comment: req.comment,
        created_by: Some(ctx.user_id.clone()),
        created_at: now,
        updated_at: now,
    };

    let saved = state.alerting.mute_rules.create(rule).await?;

    emit_cud(
        &state,
        &ctx.org_id,
        ResourceKind::MuteRule,
        CudAction::Created,
        &saved.id.0,
        &saved,
    )
    .await;

    Ok(Json(rule_view(&saved, TimestampMicros::now())))
}

#[permission("alerts.mutes.read")]
async fn get_one(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Path(id): Path<String>,
) -> Result<Json<Value>> {
    let rule = state.alerting.mute_rules.get(&Id::from_string(id)).await?;

    if rule.org_id != ctx.org_id {
        return Err(Error::forbidden("mute rule belongs to another org"));
    }

    Ok(Json(rule_view(&rule, TimestampMicros::now())))
}

#[permission("alerts.mutes.manage")]
async fn update(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Path(id): Path<String>,
    Json(req): Json<WriteReq>,
) -> Result<Json<Value>> {
    if req.name.trim().is_empty() {
        return Err(Error::invalid("name cannot be empty"));
    }

    req.window.validate()?;

    if let Some(calendar) = req.window.calendar() {
        calendar.check(&ctx.org_id)?;
    }

    let existing = state.alerting.mute_rules.get(&Id::from_string(id)).await?;

    if existing.org_id != ctx.org_id {
        return Err(Error::forbidden("mute rule belongs to another org"));
    }

    let rule = MuteRule {
        id: existing.id,
        org_id: ctx.org_id.clone(),
        name: req.name,
        enabled: req.enabled,
        matchers: req.matchers,
        window: req.window,
        comment: req.comment,
        created_by: existing.created_by,
        created_at: existing.created_at,
        updated_at: TimestampMicros::now(),
    };

    let saved = state.alerting.mute_rules.update(rule).await?;

    emit_cud(
        &state,
        &ctx.org_id,
        ResourceKind::MuteRule,
        CudAction::Updated,
        &saved.id.0,
        &saved,
    )
    .await;

    Ok(Json(rule_view(&saved, TimestampMicros::now())))
}

#[permission("alerts.mutes.manage")]
async fn remove(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Path(id): Path<String>,
) -> Result<Json<Value>> {
    let rid = Id::from_string(id);
    let existing = state.alerting.mute_rules.get(&rid).await?;

    if existing.org_id != ctx.org_id {
        return Err(Error::forbidden("mute rule belongs to another org"));
    }

    state.alerting.mute_rules.delete(&ctx.org_id, &rid).await?;

    emit_cud(
        &state,
        &ctx.org_id,
        ResourceKind::MuteRule,
        CudAction::Deleted,
        &rid.0,
        &delete_payload(&rid.0),
    )
    .await;

    Ok(Json(serde_json::json!({"deleted": true})))
}
