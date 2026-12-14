// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! The history of knowledge files: the revisions of a file, one revision's content, the files
//! deleted, and writing a revision back. Who can read a base reads its history; who can change it
//! restores.

use agent::knowledge::{KnowledgeAuthor, KnowledgeRevision};
use axum::{
    Extension, Json,
    extract::{Query, State},
};
use domain::iam::{IamContext, permission};
use kernel::{Error, Result, ids::Id};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{audit, editable, knowledge_scope};
use crate::api::AppState;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct HistoryQuery {
    scope: String,
    #[serde(default)]
    team_id: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    id: Option<String>,
}

fn revision_json(revision: &KnowledgeRevision) -> Value {
    let mut value = json!({
        "id": revision.id.0,
        "path": revision.path,
        "action": revision.action,
        "sizeBytes": revision.size_bytes,
        "contentHash": revision.content_hash,
        "previousPath": revision.previous_path,
        "chatId": revision.chat_id.as_ref().map(|chat| chat.0.clone()),
        "createdBy": revision.created_by.0,
        "createdAt": revision.created_at.0,
    });

    if let Some(content) = &revision.content {
        value["content"] = json!(content);
    }

    value
}

#[permission("agent.knowledge.read")]
pub(super) async fn history(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Query(query): Query<HistoryQuery>,
) -> Result<Json<Value>> {
    let (scope, _) = knowledge_scope(&state, &ctx, &query.scope, query.team_id.as_deref()).await?;
    let path = query.path.unwrap_or_default();

    let revisions = state
        .agent
        .knowledge
        .history(&ctx.org_id, &scope, &path)
        .await?;

    Ok(Json(json!({
        "revisions": revisions.iter().map(revision_json).collect::<Vec<_>>(),
    })))
}

#[permission("agent.knowledge.read")]
pub(super) async fn revision(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Query(query): Query<HistoryQuery>,
) -> Result<Json<Value>> {
    let (scope, _) = knowledge_scope(&state, &ctx, &query.scope, query.team_id.as_deref()).await?;
    let id = Id(query.id.unwrap_or_default());

    let revision = state
        .agent
        .knowledge
        .revision(&ctx.org_id, &scope, &id)
        .await?
        .ok_or_else(|| Error::not_found("knowledge revision not found"))?;

    Ok(Json(revision_json(&revision)))
}

#[permission("agent.knowledge.read")]
pub(super) async fn deleted(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Query(query): Query<HistoryQuery>,
) -> Result<Json<Value>> {
    let (scope, _) = knowledge_scope(&state, &ctx, &query.scope, query.team_id.as_deref()).await?;
    let deleted = state.agent.knowledge.deleted(&ctx.org_id, &scope).await?;

    Ok(Json(json!({
        "files": deleted.iter().map(revision_json).collect::<Vec<_>>(),
    })))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct RestoreReq {
    scope: String,
    #[serde(default)]
    team_id: Option<String>,
    id: String,
}

#[permission("agent.knowledge.manage")]
pub(super) async fn restore(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Json(req): Json<RestoreReq>,
) -> Result<Json<Value>> {
    let (scope, viewer) = knowledge_scope(&state, &ctx, &req.scope, req.team_id.as_deref()).await?;
    editable(&viewer, &scope)?;

    let path = state
        .agent
        .knowledge
        .restore(
            &ctx.org_id,
            &scope,
            &Id(req.id.clone()),
            &KnowledgeAuthor::person(&ctx.user_id),
        )
        .await?;

    audit(
        &state,
        &ctx,
        &scope,
        "restored",
        json!({ "path": path, "revision": req.id }),
    )
    .await;
    Ok(Json(json!({ "restored": true, "path": path })))
}
