// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post},
};
use domain::{
    iam::{IamContext, permission},
    status_page::{
        ComponentDependency, ComponentKind, ComponentLifecycle, ComponentStatus,
        ComponentVisibility, DependencyMode, MICROS_PER_DAY, StatusPage, StatusPageComponent,
        StatusPageLifecycle, StatusPageSnapshot, StatusPageVisibility,
    },
};
use kernel::{Result, ids::Id};
use serde::Deserialize;

use super::logo;
use crate::{
    api::{AppState, http::routes::activity_audit},
    app::status_page::{StatusPageComponentInput, StatusPageInput},
};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/status-pages", get(list_pages).post(create_page))
        .route(
            "/status-pages/{pageId}",
            get(get_page).put(update_page).delete(delete_page),
        )
        .route("/status-pages/{pageId}/archive", post(archive_page))
        .route("/status-pages/{pageId}/restore", post(restore_page))
        .route("/status-pages/{pageId}/components", post(create_component))
        .route(
            "/status-pages/{pageId}/components/{componentId}",
            axum::routing::put(update_component).delete(delete_component),
        )
}

#[derive(Debug, Deserialize)]
struct PageListQuery {
    lifecycle: Option<StatusPageLifecycle>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageWriteRequest {
    name: String,
    slug: String,
    #[serde(default)]
    logo_url: Option<String>,
    #[serde(default = "default_brand_color")]
    brand_color: String,
    #[serde(default = "default_timezone")]
    timezone: String,
    #[serde(default = "default_language")]
    language: String,
    #[serde(default)]
    languages: Vec<String>,
    /// Microseconds, whole days.
    #[serde(default = "default_history_window")]
    history_window: i64,
    /// Microseconds, whole days.
    #[serde(default = "default_delivery_retention")]
    delivery_retention: i64,
    /// Microseconds, whole days.
    #[serde(default = "default_private_session_lifetime")]
    private_session_lifetime: i64,
    #[serde(default = "default_visibility")]
    visibility: StatusPageVisibility,
}

impl From<PageWriteRequest> for StatusPageInput {
    fn from(value: PageWriteRequest) -> Self {
        Self {
            name: value.name,
            slug: value.slug,
            logo_url: value.logo_url,
            brand_color: value.brand_color,
            custom_domain: None,
            timezone: value.timezone,
            language: value.language,
            languages: value.languages,
            history_window: value.history_window,
            delivery_retention: value.delivery_retention,
            private_session_lifetime: value.private_session_lifetime,
            visibility: value.visibility,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ComponentWriteRequest {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default = "default_component_status")]
    status: ComponentStatus,
    #[serde(default = "default_component_visibility")]
    visibility: ComponentVisibility,
    #[serde(default = "default_component_lifecycle")]
    lifecycle: ComponentLifecycle,
    #[serde(default)]
    position: Option<i32>,
    /// Whether a change of status tells subscribers.
    #[serde(default = "notify_by_default")]
    notify: bool,
    /// A component, or a group of components; fixed once it is made.
    #[serde(default)]
    kind: ComponentKind,
    /// The group the component goes in.
    #[serde(default)]
    group_id: Option<Id>,
    /// What the component depends on; left out, it keeps its own.
    #[serde(default)]
    dependencies: Option<Vec<ComponentDependency>>,
    /// How the health of its dependencies reaches it; left out, it keeps its mode.
    #[serde(default)]
    dependency_mode: Option<DependencyMode>,
    /// Whether a status it follows tells subscribers; left out, it keeps its choice.
    #[serde(default)]
    dependency_notify: Option<bool>,
}

impl From<ComponentWriteRequest> for StatusPageComponentInput {
    fn from(value: ComponentWriteRequest) -> Self {
        Self {
            name: value.name,
            description: value.description,
            status: value.status,
            visibility: value.visibility,
            lifecycle: value.lifecycle,
            position: value.position,
            notify_subscribers: value.notify,
            kind: value.kind,
            group_id: value.group_id,
            dependencies: value.dependencies,
            dependency_mode: value.dependency_mode,
            dependency_notify: value.dependency_notify,
        }
    }
}

fn notify_by_default() -> bool {
    true
}

#[permission("status_pages.read")]
async fn list_pages(
    State(state): State<AppState>,
    Extension(context): Extension<IamContext>,
    Query(query): Query<PageListQuery>,
) -> Result<Json<Vec<StatusPage>>> {
    Ok(Json(
        state
            .status_pages
            .list_pages(&context.org_id, query.lifecycle)
            .await?,
    ))
}

#[permission("status_pages.create")]
async fn create_page(
    State(state): State<AppState>,
    Extension(context): Extension<IamContext>,
    Json(request): Json<PageWriteRequest>,
) -> Result<(StatusCode, Json<StatusPage>)> {
    let page = state
        .status_pages
        .create_page(&context.org_id, request.into())
        .await?;

    activity_audit::record(
        &state,
        &context,
        "status_page.create",
        "status_page",
        page.id.as_str(),
        serde_json::json!({"visibility": page.visibility}),
    )
    .await;

    Ok((StatusCode::CREATED, Json(page)))
}

#[permission("status_pages.read")]
async fn get_page(
    State(state): State<AppState>,
    Extension(context): Extension<IamContext>,
    Path(page_id): Path<String>,
) -> Result<Json<StatusPageSnapshot>> {
    Ok(Json(
        state
            .status_pages
            .get_snapshot(&context.org_id, &Id(page_id))
            .await?,
    ))
}

#[permission("status_pages.update")]
async fn update_page(
    State(state): State<AppState>,
    Extension(context): Extension<IamContext>,
    Path(page_id): Path<String>,
    Json(request): Json<PageWriteRequest>,
) -> Result<Json<StatusPage>> {
    let page_id = Id(page_id);

    let existing = state
        .status_pages
        .get_page(&context.org_id, &page_id)
        .await?;

    let mut input: StatusPageInput = request.into();
    input.logo_url = logo::rewrite_managed_logo_url(&existing, &input.slug, input.logo_url);
    input.custom_domain = existing.custom_domain.clone();

    let updated = state
        .status_pages
        .update_page(&context.org_id, &page_id, input)
        .await?;

    logo::cleanup_replaced_logo(&state, &existing, Some(&updated)).await;

    activity_audit::record(
        &state,
        &context,
        "status_page.update",
        "status_page",
        page_id.as_str(),
        serde_json::json!({
            "visibility": updated.visibility,
            // Audit payloads are stored as they were written: these keys keep days.
            "historyDays": updated.history_window / MICROS_PER_DAY,
            "deliveryRetentionDays": updated.delivery_retention / MICROS_PER_DAY,
            "privateSessionDays": updated.private_session_lifetime / MICROS_PER_DAY,
        }),
    )
    .await;

    Ok(Json(updated))
}

#[permission("status_pages.archive")]
async fn archive_page(
    State(state): State<AppState>,
    Extension(context): Extension<IamContext>,
    Path(page_id): Path<String>,
) -> Result<Json<StatusPage>> {
    let page_id = Id(page_id);

    let page = state
        .status_pages
        .archive_page(&context.org_id, &page_id)
        .await?;

    activity_audit::record(
        &state,
        &context,
        "status_page.archive",
        "status_page",
        page_id.as_str(),
        serde_json::json!({"purgeAfter": page.purge_after}),
    )
    .await;

    Ok(Json(page))
}

#[permission("status_pages.archive")]
async fn restore_page(
    State(state): State<AppState>,
    Extension(context): Extension<IamContext>,
    Path(page_id): Path<String>,
) -> Result<Json<StatusPage>> {
    let page_id = Id(page_id);

    let page = state
        .status_pages
        .restore_page(&context.org_id, &page_id)
        .await?;

    activity_audit::record(
        &state,
        &context,
        "status_page.restore",
        "status_page",
        page_id.as_str(),
        serde_json::json!({}),
    )
    .await;

    Ok(Json(page))
}

#[permission("status_pages.delete")]
async fn delete_page(
    State(state): State<AppState>,
    Extension(context): Extension<IamContext>,
    Path(page_id): Path<String>,
) -> Result<Json<serde_json::Value>> {
    let page_id = Id(page_id);

    let existing = state
        .status_pages
        .get_page(&context.org_id, &page_id)
        .await?;

    state
        .status_pages
        .delete_page(&context.org_id, &page_id)
        .await?;

    logo::cleanup_replaced_logo(&state, &existing, None).await;

    activity_audit::record(
        &state,
        &context,
        "status_page.delete",
        "status_page",
        page_id.as_str(),
        serde_json::json!({"lifecycle": "archived"}),
    )
    .await;

    Ok(Json(serde_json::json!({"deleted": true})))
}

#[permission("status_pages.update")]
async fn create_component(
    State(state): State<AppState>,
    Extension(context): Extension<IamContext>,
    Path(page_id): Path<String>,
    Json(request): Json<ComponentWriteRequest>,
) -> Result<(StatusCode, Json<StatusPageComponent>)> {
    let page_id = Id(page_id);

    let component = state
        .status_pages
        .create_component(&context.org_id, &page_id, request.into())
        .await?;

    record_component_audit(&state, &context, &component, "create").await;
    Ok((StatusCode::CREATED, Json(component)))
}

#[permission("status_pages.update")]
async fn update_component(
    State(state): State<AppState>,
    Extension(context): Extension<IamContext>,
    Path((page_id, component_id)): Path<(String, String)>,
    Json(request): Json<ComponentWriteRequest>,
) -> Result<Json<StatusPageComponent>> {
    let component = state
        .status_pages
        .update_component(
            &context.org_id,
            &Id(page_id),
            &Id(component_id),
            request.into(),
        )
        .await?;

    record_component_audit(&state, &context, &component, "update").await;
    Ok(Json(component))
}

#[permission("status_pages.update")]
async fn delete_component(
    State(state): State<AppState>,
    Extension(context): Extension<IamContext>,
    Path((page_id, component_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>> {
    state
        .status_pages
        .delete_component(&context.org_id, &Id(page_id), &Id(component_id.clone()))
        .await?;

    activity_audit::record(
        &state,
        &context,
        "status_page.component.delete",
        "status_page_component",
        &component_id,
        serde_json::json!({}),
    )
    .await;

    Ok(Json(serde_json::json!({"deleted": true})))
}

async fn record_component_audit(
    state: &AppState,
    context: &IamContext,
    component: &StatusPageComponent,
    verb: &str,
) {
    activity_audit::record(
        state,
        context,
        &format!("status_page.component.{verb}"),
        "status_page_component",
        component.id.as_str(),
        serde_json::json!({
            "statusPageId": component.status_page_id,
            "status": component.status,
            "visibility": component.visibility,
            "lifecycle": component.lifecycle,
            "position": component.position,
        }),
    )
    .await;
}

fn default_brand_color() -> String {
    "#4F46E5".into()
}

fn default_timezone() -> String {
    "UTC".into()
}

fn default_language() -> String {
    "en-us".into()
}

fn default_history_window() -> i64 {
    crate::app::status_page::DEFAULT_STATUS_PAGE_HISTORY_WINDOW
}

fn default_delivery_retention() -> i64 {
    crate::app::status_page::DEFAULT_STATUS_PAGE_DELIVERY_RETENTION
}

fn default_private_session_lifetime() -> i64 {
    crate::app::status_page::DEFAULT_STATUS_PAGE_PRIVATE_SESSION_LIFETIME
}

fn default_visibility() -> StatusPageVisibility {
    StatusPageVisibility::Public
}

fn default_component_status() -> ComponentStatus {
    ComponentStatus::Operational
}

fn default_component_visibility() -> ComponentVisibility {
    ComponentVisibility::Enabled
}

fn default_component_lifecycle() -> ComponentLifecycle {
    ComponentLifecycle::Active
}
