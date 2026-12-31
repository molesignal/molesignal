// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Scheduled pipelines CRUD。Admin+。
//!
//! cron 字段限于 `every:Ns/m/h`；future 跑完整 cron 解析时不破坏字段。

use std::collections::{BTreeMap, HashMap};

use axum::{
    Extension, Json, Router,
    body::Body,
    extract::{Path, Query, State},
    http::header::CONTENT_TYPE,
    response::Response,
    routing::{get, post},
};
use domain::{
    iam::{IamContext, permission, resource_permission},
    pipeline::scheduled::ScheduledConfig,
    query::{QueryLanguage, QueryRequest, StreamHint},
};
use kernel::{
    Error, Result,
    ids::Id,
    time::{TimeRange, TimestampMicros},
};
use postgres::repositories::pipelines::runs::{PipelineRun, PipelineRunSummary};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    api::{AppState, http::middleware::ProtectedResource},
    app::reporting::RunAsProfile,
    infra::pipeline::{ScheduledPipeline, exec::parse_signal_type, scheduled::state::RunState},
};

mod audit_reader;
mod limits;
mod validation;

const MAX_BACKFILL_WINDOW_MICROS: i64 = 31 * 24 * 3600 * 1_000_000;
const OVERVIEW_WINDOW_MICROS: i64 = 24 * 3600 * 1_000_000;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/scheduled_pipelines", get(list).post(create))
        .route(
            "/scheduled_pipelines/{id}",
            get(get_one).put(update).delete(delete),
        )
        .route("/scheduled_pipelines/{id}/runs", get(list_runs))
        .route("/scheduled_pipelines/{id}/limits", get(limits::today))
        .route("/scheduled_pipelines/{id}/backfill", post(submit_backfill))
}

#[async_trait::async_trait]
impl ProtectedResource for ScheduledPipeline {
    type Id = Id;

    async fn load(state: &AppState, id: Self::Id) -> Result<Self> {
        state.storage.scheduled_pipelines.get_by_id(&id).await
    }

    fn organization_id(&self) -> &Id {
        &self.org_id
    }

    fn resource_type(&self) -> &str {
        "pipeline"
    }

    fn resource_id(&self) -> &str {
        self.id.as_str()
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateReq {
    pub name: String,
    pub source_stream: String,
    pub target_stream: String,
    pub function_steps: Value,
    pub cron: String,
    #[serde(default = "default_lookback")]
    pub lookback: i64,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateReq {
    pub name: String,
    pub source_stream: String,
    pub target_stream: String,
    pub function_steps: Value,
    pub cron: String,
    pub lookback: i64,
    pub enabled: bool,
}

fn update_permissions(existing: &ScheduledPipeline, request: &UpdateReq) -> Vec<&'static str> {
    let enabled_changed = existing.enabled != request.enabled;
    let mut permissions = Vec::with_capacity(2);

    if validation::configuration_changed(existing, request) || !enabled_changed {
        permissions.push("pipelines.edit");
    }

    if enabled_changed {
        permissions.push("pipelines.pause");
    }

    permissions
}

fn default_lookback() -> i64 {
    300_000_000
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Resp {
    pub id: String,
    pub name: String,
    pub source_stream: String,
    pub target_stream: String,
    pub function_steps: Value,
    pub cron: String,
    pub lookback: i64,
    pub enabled: bool,
    pub last_run_at: Option<i64>,
    /// Per source, the time before which its events have been handled.
    pub read_until: BTreeMap<String, i64>,
    /// The soonest planned retry of a window that failed.
    pub retry: Option<RetryResp>,
    /// An alert pipeline's count of today's events (UTC): `day`, `processed`, `dropped`, `failed`,
    /// and the latest drop and failure (`last_dropped`, `last_failed`).
    pub alert_record: Option<Value>,
    /// Whose access a pipeline that reads `_audit` reads it with: whoever last saved it.
    pub audit_reader_id: Option<String>,
    /// Their name and email; `None` when the user no longer exists.
    pub audit_reader: Option<RunAsProfile>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RetryResp {
    pub source: String,
    /// The attempt the retry will be.
    pub attempt: u32,
    pub next_at: i64,
    pub error: String,
}

fn to_resp(p: ScheduledPipeline) -> Resp {
    let state = RunState::from_value(&p.run_state);

    let retry = state
        .sources
        .iter()
        .filter_map(|(source, state)| Some((source, state.retry.as_ref()?)))
        .min_by_key(|(_, retry)| retry.next_at)
        .map(|(source, retry)| RetryResp {
            source: source.clone(),
            attempt: retry.failures + 1,
            next_at: retry.next_at,
            error: retry.error.clone(),
        });

    Resp {
        id: p.id.0,
        name: p.name,
        source_stream: p.source_stream,
        target_stream: p.target_stream,
        function_steps: p.function_steps,
        cron: p.cron,
        lookback: i64::from(p.lookback_secs) * 1_000_000,
        enabled: p.enabled,
        last_run_at: p.last_run_at.map(|t| t.0),
        read_until: state
            .sources
            .iter()
            .map(|(source, state)| (source.clone(), state.read_until))
            .collect(),
        retry,
        alert_record: p.run_state.get("alert").cloned(),
        audit_reader_id: p.audit_reader_id.map(|id| id.0),
        audit_reader: None,
        created_at: p.created_at.0,
        updated_at: p.updated_at.0,
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListResp {
    #[serde(flatten)]
    pub pipeline: Resp,
    pub last_run_state: Option<String>,
    pub last_run_started_at: Option<i64>,
    pub last_run_finished_at: Option<i64>,
    pub last_run_scanned_rows: Option<i64>,
    pub last_run_error: Option<String>,
    pub runs_24h: i64,
    pub succeeded_runs_24h: i64,
    pub failed_runs_24h: i64,
}

fn to_list_resp(pipeline: ScheduledPipeline, summary: Option<&PipelineRunSummary>) -> ListResp {
    ListResp {
        pipeline: to_resp(pipeline),
        last_run_state: summary.map(|item| item.last_state.as_str().to_string()),
        last_run_started_at: summary.map(|item| item.last_started_at.0),
        last_run_finished_at: summary.and_then(|item| item.last_finished_at.map(|time| time.0)),
        last_run_scanned_rows: summary.map(|item| item.last_scanned_rows),
        last_run_error: summary.and_then(|item| item.last_error.clone()),
        runs_24h: summary.map_or(0, |item| item.runs_in_window),
        succeeded_runs_24h: summary.map_or(0, |item| item.succeeded_runs_in_window),
        failed_runs_24h: summary.map_or(0, |item| item.failed_runs_in_window),
    }
}

#[permission("pipelines.read")]
async fn list(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
) -> Result<Json<Vec<ListResp>>> {
    let pipelines = state.storage.scheduled_pipelines.list(&ctx.org_id).await?;
    let since = TimestampMicros::now().0 - OVERVIEW_WINDOW_MICROS;

    let summaries: HashMap<String, PipelineRunSummary> = state
        .storage
        .pipeline_runs
        .summaries(&ctx.org_id, since)
        .await?
        .into_iter()
        .map(|summary| (summary.pipeline_id.0.clone(), summary))
        .collect();

    let mut items: Vec<ListResp> = pipelines
        .into_iter()
        .map(|pipeline| {
            let summary = summaries.get(&pipeline.id.0);
            to_list_resp(pipeline, summary)
        })
        .collect();

    audit_reader::name_readers(&state, items.iter_mut().map(|i| &mut i.pipeline).collect()).await;

    Ok(Json(items))
}

#[resource_permission(
    action = "pipelines.read",
    resource = ScheduledPipeline,
    id = Id(id),
    bind = pipeline
)]
async fn get_one(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Path(id): Path<String>,
) -> Result<Json<Resp>> {
    Ok(Json(audit_reader::named(&state, to_resp(pipeline)).await))
}

#[permission("pipelines.create")]
async fn create(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Json(req): Json<CreateReq>,
) -> Result<Json<Resp>> {
    let source_stream = req.source_stream.trim().to_string();
    let target_stream = req.target_stream.trim().to_string();

    validation::validate(
        &source_stream,
        &target_stream,
        &req.function_steps,
        &req.cron,
        validation::lookback_secs(req.lookback),
    )?;
    validation::check_references(&state, &req.function_steps, &ctx.org_id).await?;
    let audit_reader_id = validation::audit_reader(&ctx, &source_stream, &req.function_steps)?;

    let now = TimestampMicros::now();

    let p = ScheduledPipeline {
        id: Id::new(),
        org_id: ctx.org_id.clone(),
        name: req.name,
        source_stream,
        target_stream,
        function_steps: req.function_steps,
        cron: req.cron,
        lookback_secs: validation::lookback_secs(req.lookback),
        last_run_at: None,
        run_state: serde_json::json!({}),
        audit_reader_id,
        enabled: req.enabled,
        created_at: now,
        updated_at: now,
    };

    let p = state.storage.scheduled_pipelines.create(p).await?;
    Ok(Json(audit_reader::named(&state, to_resp(p)).await))
}

#[resource_permission(
    action = resolve_all(|pipeline: &ScheduledPipeline| Ok(update_permissions(pipeline, &req))),
    resource = ScheduledPipeline,
    id = Id(id),
    bind = existing
)]
async fn update(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Path(id): Path<String>,
    Json(req): Json<UpdateReq>,
) -> Result<Json<Resp>> {
    let source_stream = req.source_stream.trim().to_string();
    let target_stream = req.target_stream.trim().to_string();

    validation::validate(
        &source_stream,
        &target_stream,
        &req.function_steps,
        &req.cron,
        validation::lookback_secs(req.lookback),
    )?;
    validation::check_references(&state, &req.function_steps, &existing.org_id).await?;
    let audit_reader_id = validation::audit_reader_after(&ctx, &existing, &req)?;

    let p = ScheduledPipeline {
        id: existing.id,
        org_id: existing.org_id,
        name: req.name,
        source_stream,
        target_stream,
        function_steps: req.function_steps,
        cron: req.cron,
        lookback_secs: validation::lookback_secs(req.lookback),
        last_run_at: existing.last_run_at,
        run_state: existing.run_state,
        audit_reader_id,
        enabled: req.enabled,
        created_at: existing.created_at,
        updated_at: TimestampMicros::now(),
    };

    let p = state.storage.scheduled_pipelines.update(p).await?;
    Ok(Json(audit_reader::named(&state, to_resp(p)).await))
}

#[resource_permission(
    action = "pipelines.delete",
    resource = ScheduledPipeline,
    id = Id(id),
    bind = pipeline
)]
async fn delete(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Path(id): Path<String>,
) -> Result<Json<Value>> {
    state
        .storage
        .scheduled_pipelines
        .delete(&pipeline.org_id, &pipeline.id)
        .await?;

    Ok(Json(serde_json::json!({"deleted": true})))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListRunsQuery {
    #[serde(default = "default_run_limit")]
    pub limit: i64,
    pub before_time: Option<i64>,
}

fn default_run_limit() -> i64 {
    50
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunResp {
    pub id: String,
    pub pipeline_id: String,
    pub state: String,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    pub scanned_rows: i64,
    pub written_rows: i64,
    pub dropped_rows: i64,
    pub failed_rows: i64,
    pub attempt: i32,
    pub error: Option<String>,
    pub warning: Option<String>,
}

fn to_run_resp(r: PipelineRun) -> RunResp {
    RunResp {
        id: r.id.0,
        pipeline_id: r.pipeline_id.0,
        state: r.state.as_str().to_string(),
        started_at: r.started_at.0,
        finished_at: r.finished_at.map(|t| t.0),
        scanned_rows: r.scanned_rows,
        written_rows: r.written_rows,
        dropped_rows: r.dropped_rows,
        failed_rows: r.failed_rows,
        attempt: r.attempt,
        error: r.error,
        warning: r.warning,
    }
}

/// `GET /scheduled_pipelines/{id}/runs` — pipeline 执行历史。
/// Cross-org 命中（unknown 或他 org）统一返 404，不区分。
#[resource_permission(
    action = "pipelines.read",
    resource = ScheduledPipeline,
    id = Id(id),
    bind = pipeline
)]
async fn list_runs(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Path(id): Path<String>,
    Query(q): Query<ListRunsQuery>,
) -> Result<Json<Vec<RunResp>>> {
    let rows = state
        .storage
        .pipeline_runs
        .list(&pipeline.org_id, &pipeline.id, q.limit, q.before_time)
        .await?;

    Ok(Json(rows.into_iter().map(to_run_resp).collect()))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackfillReq {
    pub start_time: i64,
    pub end_time: i64,
}

#[derive(Debug, Serialize)]
pub struct BackfillResp {
    /// One job per source the pipeline reads.
    pub jobs: Vec<BackfillJob>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackfillJob {
    pub source: String,
    pub job_id: String,
    pub monitor: String,
}

/// `POST /scheduled_pipelines/{id}/backfill` — 提交一次 backfill。复用 search-job 通道，
/// pipeline 读的每个源各一个任务。
#[resource_permission(
    action = "pipelines.run",
    resource = ScheduledPipeline,
    id = Id(id),
    bind = pipeline
)]
async fn submit_backfill(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Path(id): Path<String>,
    Json(req): Json<BackfillReq>,
) -> Result<Response> {
    if domain::pipeline::realtime::is_realtime(&pipeline.function_steps)
        || domain::pipeline::alert::is_alert(&pipeline.function_steps)
    {
        return Err(Error::invalid(
            "realtime and alert pipelines do not support backfill",
        ));
    }

    // A backfill reads with the access of whoever starts it.
    validation::audit_reader(&ctx, &pipeline.source_stream, &pipeline.function_steps)?;

    if req.end_time <= req.start_time {
        return Err(Error::invalid("endTime must be greater than startTime"));
    }

    let window = req.end_time - req.start_time;

    if window > MAX_BACKFILL_WINDOW_MICROS {
        return Err(Error::invalid("backfill window must be <= 31 days"));
    }

    let stream_type = parse_signal_type(&pipeline.function_steps);

    let config = ScheduledConfig::parse(
        &pipeline.function_steps,
        &pipeline.source_stream,
        &pipeline.target_stream,
    )?;

    let mut jobs = Vec::with_capacity(config.sources.len());

    // 合成 QueryRequest 读源：每个源 + 用户窗口，`SELECT *` 取原始行。request_json 里带上
    // `pipeline_id`，SearchJob worker 据此对结果跑处理步骤 → 写目标 stream → connector egress →
    // 死信（见 bootstrap workers::pipeline_exec）。
    for source in config.sources {
        let synth = QueryRequest {
            org_id: pipeline.org_id.clone(),
            language: QueryLanguage::Sql,
            statement: format!("SELECT * FROM {source}"),
            time_range: TimeRange::new(
                TimestampMicros(req.start_time),
                TimestampMicros(req.end_time),
            ),
            stream: Some(StreamHint {
                name: source.clone(),
                stream_type,
            }),
            limit: None,
            step: None,
            federation_clusters: Vec::new(),
        };

        let job = state
            .search_jobs
            .submit_backfill(
                pipeline.org_id.clone(),
                ctx.user_id.clone(),
                ctx.organization_role_key().to_string(),
                synth,
                pipeline.id.clone(),
                window,
                None,
            )
            .await?;

        jobs.push(BackfillJob {
            source,
            monitor: format!("/api/v1/query/jobs/{}", job.id.0),
            job_id: job.id.0,
        });
    }

    let body = BackfillResp { jobs };

    let resp = Response::builder()
        .status(202)
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap_or_default()))
        .map_err(|e| Error::internal(format!("response build: {e}")))?;

    Ok(resp)
}
