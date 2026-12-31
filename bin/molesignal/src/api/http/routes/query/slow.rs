// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Slow queries: recorded as `/query` answers them, listed with advice at `GET /query/slow`.

use axum::{Extension, Json, extract::State};
use domain::{
    iam::{IamContext, permission},
    query::{QueryLanguage, QueryRequest},
};
use kernel::{Result, ids::Id, time::TimestampMicros};
use serde_json::Value;

use crate::api::AppState;

/// 慢查询采集的捕获阈值（微秒）：低于 engine 的 `slow_query` 规则阈值，以便提前留存
/// 临界慢查询供分析。
const SLOW_QUERY_CAPTURE_MICROS: u64 = 1_000_000;

/// 慢查询记录要的请求字段，在请求被执行消费之前取下。
pub(super) struct SlowQueryCapture {
    language: QueryLanguage,
    statement: String,
    /// 时间窗长度（微秒）。
    time_range: i64,
}

impl SlowQueryCapture {
    pub(super) fn of(req: &QueryRequest) -> Self {
        Self {
            language: req.language,
            statement: req.statement.clone(),
            time_range: (req.time_range.end.0 - req.time_range.start.0).max(0),
        }
    }

    /// 查询超阈值时 best-effort 记录慢查询（异步、不阻塞响应、失败仅 warn）。
    pub(super) fn record(
        self,
        state: &AppState,
        org_id: &Id,
        duration: u64,
        scanned_rows: u64,
        returned_rows: u64,
    ) {
        if duration < SLOW_QUERY_CAPTURE_MICROS {
            return;
        }

        let repo = state.agent.slow_queries.clone();
        let now = TimestampMicros::now();

        let row = domain::query::SlowQuery {
            id: Id::new(),
            org_id: org_id.clone(),
            fingerprint: crate::app::recommendations::query_fingerprint(
                self.language,
                &self.statement,
            ),
            language: self.language,
            statement: self.statement,
            scanned_rows: scanned_rows as i64,
            returned_rows: returned_rows as i64,
            duration: duration as i64,
            time_range: Some(self.time_range),
            hit_count: 1,
            first_seen: now,
            last_seen: now,
        };

        signals::trace_context::spawn_with_current_trace_context(async move {
            if let Err(e) = repo.record(row).await {
                tracing::warn!(error = %e, "record slow query failed");
            }
        });
    }
}

/// 最近慢查询 + 各自的优化建议（按需在读路径用启发式引擎计算）。
#[permission(any("query.slow.read", "sys.telemetry.read"))]
pub(super) async fn list(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
) -> Result<Json<Value>> {
    let rows = state
        .agent
        .slow_queries
        .list_recent(&ctx.org_id, 50)
        .await?;

    let items: Vec<Value> = rows
        .iter()
        .map(|sq| {
            let recommendations = crate::app::recommendations::analyze(
                &crate::app::recommendations::QueryProfile::from(sq),
            );

            serde_json::json!({ "slowQuery": sq, "recommendations": recommendations })
        })
        .collect();

    Ok(Json(serde_json::json!({ "items": items })))
}
