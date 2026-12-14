// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! 重大事件与内部复盘：
//!
//! - `GET /incidents/{id}/response`：宣布了没有、角色、作战室、会议、任务；
//! - `POST /incidents/{id}/declare`、`PUT /incidents/{id}/roles`、
//!   `POST /incidents/{id}/tasks`、`PUT/DELETE /incidents/{id}/tasks/{task_id}`、
//!   `POST /incidents/{id}/status-updates`：处置（宣布要 `incidents.escalate`，其余要 `incidents.update`）；
//! - `GET/PUT /incidents/response/settings`：组织的设置（看要 `incidents.response.read`，改要 `incidents.response.manage`）。会议的密钥
//!   随 `secrets` 写入，只写不读，读出来只有 `secrets_set`；还带上能建作战室的连接器类型 `war_room_types`；
//! - `GET /incidents/postmortems`、`GET/POST /incidents/{id}/postmortem`、`PUT /incidents/postmortems/{id}`、
//!   `POST /incidents/postmortems/{id}/actions`、`PUT/DELETE /incidents/postmortems/{id}/actions/{action_id}`、
//!   `POST /incidents/postmortems/{id}/actions/{action_id}/ticket`：复盘（看要 `incidents.postmortems.read`，改要
//!   `incidents.postmortems.manage`）。

use std::collections::BTreeMap;

use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    routing::{get, post, put},
};
use domain::{
    alerting::{
        incident::Incident,
        postmortem::{ActionItemStatus, Postmortem, PostmortemStatus},
        response::{ResponseRole, ResponseSettings, StatusUpdate},
    },
    iam::{IamContext, permission, resource_permission},
};
use kernel::{Error, Result, ids::Id, time::TimestampMicros};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    api::{AppState, http::routes::activity_audit},
    app::alerting::{
        postmortems::{ActionPatch, PostmortemPatch},
        response::war_room::WAR_ROOM_TYPES,
    },
};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/incidents/{id}/response", get(get_response))
        .route("/incidents/{id}/declare", post(declare))
        .route("/incidents/{id}/roles", put(assign_role))
        .route("/incidents/{id}/tasks", post(add_task))
        .route(
            "/incidents/{id}/tasks/{taskId}",
            put(update_task).delete(delete_task),
        )
        .route("/incidents/{id}/status-updates", post(status_update))
        .route(
            "/incidents/response/settings",
            get(get_settings).put(save_settings),
        )
        .route("/incidents/postmortems", get(list_postmortems))
        .route(
            "/incidents/{id}/postmortem",
            get(incident_postmortem).post(create_postmortem),
        )
        .route("/incidents/postmortems/{id}", put(update_postmortem))
        .route("/incidents/postmortems/{id}/actions", post(add_action))
        .route(
            "/incidents/postmortems/{id}/actions/{actionId}",
            put(update_action).delete(delete_action),
        )
        .route(
            "/incidents/postmortems/{id}/actions/{actionId}/ticket",
            post(action_ticket),
        )
}

/// 分清没传与传了 null：没传是 `None`，null 是 `Some(None)`。
fn present<'de, D, T>(deserializer: D) -> std::result::Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

async fn response_json(state: &AppState, incident: &Incident) -> Result<Value> {
    let (response, tasks) = state.alerting.response.get(incident).await?;

    Ok(json!({ "response": response, "tasks": tasks }))
}

#[resource_permission(action = "incidents.read", resource = Incident, id = Id::from_string(id), bind = incident)]
async fn get_response(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Path(id): Path<String>,
) -> Result<Json<Value>> {
    Ok(Json(response_json(&state, &incident).await?))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeclareReq {
    #[serde(default)]
    commander_id: Option<Id>,
}

#[resource_permission(action = "incidents.escalate", resource = Incident, id = Id::from_string(id), bind = incident)]
async fn declare(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Path(id): Path<String>,
    Json(req): Json<DeclareReq>,
) -> Result<Json<Value>> {
    state
        .alerting
        .response
        .declare(&incident, Some(ctx.principal_id()), req.commander_id)
        .await?;

    activity_audit::record(
        &state,
        &ctx,
        "incident.declared_major",
        "incident",
        &incident.id.0,
        json!({}),
    )
    .await;

    Ok(Json(response_json(&state, &incident).await?))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RoleReq {
    role: ResponseRole,
    #[serde(default)]
    user_id: Option<Id>,
}

#[resource_permission(action = "incidents.update", resource = Incident, id = Id::from_string(id), bind = incident)]
async fn assign_role(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Path(id): Path<String>,
    Json(req): Json<RoleReq>,
) -> Result<Json<Value>> {
    state
        .alerting
        .response
        .assign_role(&incident, req.role, req.user_id, ctx.principal_id())
        .await?;

    Ok(Json(response_json(&state, &incident).await?))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TaskReq {
    #[serde(default)]
    title: Option<String>,
    /// 不传不改；传 null 撤下负责人。
    #[serde(default, deserialize_with = "present")]
    assignee_id: Option<Option<Id>>,
    #[serde(default)]
    done: Option<bool>,
}

#[resource_permission(action = "incidents.update", resource = Incident, id = Id::from_string(id), bind = incident)]
async fn add_task(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Path(id): Path<String>,
    Json(req): Json<TaskReq>,
) -> Result<Json<Value>> {
    let task = state
        .alerting
        .response
        .add_task(
            &incident,
            req.title.as_deref().unwrap_or_default(),
            req.assignee_id.flatten(),
            ctx.principal_id(),
        )
        .await?;

    Ok(Json(serde_json::to_value(task).unwrap_or(Value::Null)))
}

#[resource_permission(action = "incidents.update", resource = Incident, id = Id::from_string(id), bind = incident)]
async fn update_task(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Path((id, task_id)): Path<(String, String)>,
    Json(req): Json<TaskReq>,
) -> Result<Json<Value>> {
    let task = state
        .alerting
        .response
        .update_task(
            &incident,
            &Id::from_string(task_id),
            req.title.as_deref(),
            req.assignee_id,
            req.done,
            ctx.principal_id(),
        )
        .await?;

    Ok(Json(serde_json::to_value(task).unwrap_or(Value::Null)))
}

#[resource_permission(action = "incidents.update", resource = Incident, id = Id::from_string(id), bind = incident)]
async fn delete_task(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Path((id, task_id)): Path<(String, String)>,
) -> Result<Json<Value>> {
    if !state
        .alerting
        .response
        .repository()
        .delete_task(&incident.org_id, &incident.id, &Id::from_string(task_id))
        .await?
    {
        return Err(Error::not_found("task not found"));
    }

    Ok(Json(json!({ "deleted": true })))
}

#[resource_permission(action = "incidents.update", resource = Incident, id = Id::from_string(id), bind = incident)]
async fn status_update(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Path(id): Path<String>,
    Json(req): Json<StatusUpdate>,
) -> Result<Json<Value>> {
    state
        .alerting
        .response
        .status_update(&incident, req, ctx.principal_id())
        .await?;

    Ok(Json(json!({ "sent": true })))
}

#[permission("incidents.response.read")]
async fn get_settings(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
) -> Result<Json<Value>> {
    let settings = state
        .alerting
        .response
        .repository()
        .settings(&ctx.org_id)
        .await?;

    Ok(Json(settings_json(&settings)))
}

/// 给页面的设置：密钥不出库，另附能建作战室的连接器类型。
fn settings_json(settings: &ResponseSettings) -> Value {
    let mut value = serde_json::to_value(settings).unwrap_or(Value::Null);

    if let Some(object) = value.as_object_mut() {
        object.insert("warRoomTypes".into(), json!(WAR_ROOM_TYPES));
    }

    value
}

#[derive(Deserialize)]
struct SettingsReq {
    #[serde(flatten)]
    settings: ResponseSettings,
    /// 新填的会议密钥；留空的保持原样。
    #[serde(default)]
    secrets: BTreeMap<String, String>,
}

#[permission("incidents.response.manage")]
async fn save_settings(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Json(req): Json<SettingsReq>,
) -> Result<Json<Value>> {
    let saved = state
        .alerting
        .response
        .save_settings(&ctx.org_id, req.settings, req.secrets, ctx.principal_id())
        .await?;

    activity_audit::record(
        &state,
        &ctx,
        "incident_response.settings_updated",
        "organization",
        &ctx.org_id.0,
        json!({}),
    )
    .await;

    Ok(Json(settings_json(&saved)))
}

#[permission("incidents.postmortems.read")]
async fn list_postmortems(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
) -> Result<Json<Value>> {
    let postmortems = state.alerting.postmortems.list(&ctx.org_id).await?;

    Ok(Json(json!({ "postmortems": postmortems })))
}

async fn postmortem_json(state: &AppState, postmortem: &Postmortem) -> Result<Value> {
    let actions = state
        .alerting
        .postmortems
        .repository()
        .list_actions(&postmortem.org_id, &postmortem.id)
        .await?;

    Ok(json!({ "postmortem": postmortem, "actions": actions }))
}

#[resource_permission(action = "incidents.read", resource = Incident, id = Id::from_string(id), bind = incident)]
async fn incident_postmortem(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Path(id): Path<String>,
) -> Result<Json<Value>> {
    crate::api::http::middleware::Permission::require_key(&ctx, "incidents.postmortems.read")?;

    match state
        .alerting
        .postmortems
        .repository()
        .for_incident(&incident.org_id, &incident.id)
        .await?
    {
        Some(postmortem) => Ok(Json(postmortem_json(&state, &postmortem).await?)),
        None => Ok(Json(json!({ "postmortem": null, "actions": [] }))),
    }
}

#[derive(Deserialize)]
struct CreatePostmortemReq {
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: String,
}

#[resource_permission(action = "incidents.read", resource = Incident, id = Id::from_string(id), bind = incident)]
async fn create_postmortem(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Path(id): Path<String>,
    Json(req): Json<CreatePostmortemReq>,
) -> Result<Json<Value>> {
    crate::api::http::middleware::Permission::require_key(&ctx, "incidents.postmortems.manage")?;

    let postmortem = state
        .alerting
        .postmortems
        .create(&incident, &req.title, &req.body, ctx.principal_id())
        .await?;

    activity_audit::record(
        &state,
        &ctx,
        "postmortem.created",
        "incident",
        &incident.id.0,
        json!({ "postmortemId": postmortem.id }),
    )
    .await;

    Ok(Json(postmortem_json(&state, &postmortem).await?))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdatePostmortemReq {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    status: Option<PostmortemStatus>,
    #[serde(default, deserialize_with = "present")]
    owner_id: Option<Option<Id>>,
    #[serde(default)]
    reviewer_ids: Option<Vec<Id>>,
}

async fn own_postmortem(state: &AppState, ctx: &IamContext, id: &str) -> Result<Postmortem> {
    state
        .alerting
        .postmortems
        .repository()
        .get(&ctx.org_id, &Id::from_string(id))
        .await?
        .ok_or_else(|| Error::not_found("postmortem not found"))
}

#[permission("incidents.postmortems.manage")]
async fn update_postmortem(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Path(id): Path<String>,
    Json(req): Json<UpdatePostmortemReq>,
) -> Result<Json<Value>> {
    let postmortem = state
        .alerting
        .postmortems
        .update(
            &ctx.org_id,
            &Id::from_string(id),
            PostmortemPatch {
                title: req.title,
                body: req.body,
                status: req.status,
                owner_id: req.owner_id,
                reviewer_ids: req.reviewer_ids,
            },
        )
        .await?;

    Ok(Json(postmortem_json(&state, &postmortem).await?))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActionReq {
    #[serde(default)]
    title: Option<String>,
    #[serde(default, deserialize_with = "present")]
    owner_id: Option<Option<Id>>,
    #[serde(default, deserialize_with = "present")]
    due_at: Option<Option<i64>>,
    #[serde(default)]
    status: Option<ActionItemStatus>,
}

#[permission("incidents.postmortems.manage")]
async fn add_action(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Path(id): Path<String>,
    Json(req): Json<ActionReq>,
) -> Result<Json<Value>> {
    let postmortem = own_postmortem(&state, &ctx, &id).await?;
    let item = state
        .alerting
        .postmortems
        .add_action(
            &postmortem,
            req.title.as_deref().unwrap_or_default(),
            req.owner_id.flatten(),
            req.due_at.flatten().map(TimestampMicros),
        )
        .await?;

    Ok(Json(serde_json::to_value(item).unwrap_or(Value::Null)))
}

#[permission("incidents.postmortems.manage")]
async fn update_action(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Path((id, action_id)): Path<(String, String)>,
    Json(req): Json<ActionReq>,
) -> Result<Json<Value>> {
    let postmortem = own_postmortem(&state, &ctx, &id).await?;
    let item = state
        .alerting
        .postmortems
        .update_action(
            &postmortem,
            &Id::from_string(action_id),
            ActionPatch {
                title: req.title,
                owner_id: req.owner_id,
                due_at: req.due_at.map(|due| due.map(TimestampMicros)),
                status: req.status,
            },
        )
        .await?;

    Ok(Json(serde_json::to_value(item).unwrap_or(Value::Null)))
}

#[permission("incidents.postmortems.manage")]
async fn delete_action(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Path((id, action_id)): Path<(String, String)>,
) -> Result<Json<Value>> {
    let postmortem = own_postmortem(&state, &ctx, &id).await?;

    if !state
        .alerting
        .postmortems
        .repository()
        .delete_action(
            &postmortem.org_id,
            &postmortem.id,
            &Id::from_string(action_id),
        )
        .await?
    {
        return Err(Error::not_found("action item not found"));
    }

    Ok(Json(json!({ "deleted": true })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActionTicketReq {
    connector_id: Id,
}

#[permission("incidents.postmortems.manage")]
async fn action_ticket(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Path((id, action_id)): Path<(String, String)>,
    Json(req): Json<ActionTicketReq>,
) -> Result<Json<Value>> {
    let postmortem = own_postmortem(&state, &ctx, &id).await?;
    let incident = state
        .alerting
        .response
        .incident(&ctx.org_id, &postmortem.incident_id)
        .await?;
    let item = state
        .alerting
        .postmortems
        .ticket_for_action(
            &postmortem,
            &incident,
            &Id::from_string(action_id),
            &req.connector_id,
            ctx.principal_id(),
        )
        .await?;

    Ok(Json(serde_json::to_value(item).unwrap_or(Value::Null)))
}
