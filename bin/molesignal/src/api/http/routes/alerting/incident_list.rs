// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! 事件列表：`GET /incidents?scope=active|all&windowSecs=`。默认只列进行中的；`all` 列窗口内的
//! 历史，并合并仍在进行的长周期事件。每条只带列表要的少量上下文，开了作战室或会议的带上地址。

use std::collections::{HashMap, HashSet};

use axum::{
    Extension, Json,
    extract::{Query, State},
};
use domain::{
    alerting::{incident::Incident, response::IncidentRooms},
    iam::{IamContext, permission},
};
use kernel::{Result, ids::Id, time::TimestampMicros};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::api::AppState;

/// list endpoint 只暴露最小跨信号 handle（top 1 trace_id / host / service），
/// 并且去掉 `triggering_query.sample_values` 以控制大列表的 payload 体积。
/// drawer 打开时通过 `GET /incidents/{id}` 获取完整 context。
const LIST_HANDLES_PER_INCIDENT: usize = 1;

fn shrink_for_list(mut i: Incident) -> Incident {
    i.trace_ids.truncate(LIST_HANDLES_PER_INCIDENT);
    i.host_ids.truncate(LIST_HANDLES_PER_INCIDENT);
    i.affected_services.truncate(LIST_HANDLES_PER_INCIDENT);
    // detail-only：list 不携带触发查询样本，避免 1000 个 incident × 20 行样本的 payload 膨胀。
    i.triggering_query = None;
    i
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct IncidentListQuery {
    /// `active`（默认）只返回 open / acknowledged；`all` 返回窗口内历史，
    /// 并始终合并仍活跃的长周期事件，避免超过窗口的未恢复事件消失。
    scope: Option<String>,
    /// `scope=all` 的回看窗口。默认 7 天，限制在 1 小时到 365 天。
    window_secs: Option<u64>,
}

#[permission("incidents.read")]
pub(super) async fn list_incidents(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Query(query): Query<IncidentListQuery>,
) -> Result<Json<Value>> {
    let mut incidents = if query.scope.as_deref() == Some("all") {
        let window_secs = query
            .window_secs
            .unwrap_or(7 * 24 * 60 * 60)
            .clamp(60 * 60, 365 * 24 * 60 * 60);

        let since = TimestampMicros(
            TimestampMicros::now().0 - i64::try_from(window_secs).unwrap_or(i64::MAX) * 1_000_000,
        );

        let mut recent = state
            .alerting
            .service
            .incidents
            .list_since(&ctx.org_id, since)
            .await?;

        let active = state
            .alerting
            .service
            .list_incidents_active(&ctx.org_id)
            .await?;

        let mut seen: HashSet<String> = recent.iter().map(|item| item.id.0.clone()).collect();

        recent.extend(
            active
                .into_iter()
                .filter(|item| seen.insert(item.id.0.clone())),
        );

        recent
    } else {
        state
            .alerting
            .service
            .list_incidents_active(&ctx.org_id)
            .await?
    };

    // 并入了别的事件的只在主事件详情里列出。
    incidents.retain(|item| !item.is_merged());
    incidents.sort_by_key(|item| std::cmp::Reverse(item.created_at.0));
    let ids = incidents
        .iter()
        .map(|item| item.id.clone())
        .collect::<Vec<_>>();
    let rooms: HashMap<Id, IncidentRooms> = state
        .alerting
        .response
        .repository()
        .rooms(&ctx.org_id, &ids)
        .await?
        .into_iter()
        .map(|rooms| (rooms.incident_id.clone(), rooms))
        .collect();

    let items = incidents
        .into_iter()
        .map(shrink_for_list)
        .map(|incident| with_rooms(incident, &rooms))
        .collect::<Vec<_>>();

    Ok(Json(Value::Array(items)))
}

/// 列表上的一条事件：开了作战室或会议的，带上进去的地址（`warRoom`：平台与地址，`meetingUrl`）。
fn with_rooms(incident: Incident, rooms: &HashMap<Id, IncidentRooms>) -> Value {
    let found = rooms.get(&incident.id);
    let mut value = serde_json::to_value(incident).unwrap_or(Value::Null);

    if let (Some(found), Some(object)) = (found, value.as_object_mut()) {
        if let Some(room) = found.war_room.as_ref().filter(|room| !room.url.is_empty()) {
            object.insert(
                "warRoom".into(),
                json!({ "platform": room.platform, "url": room.url }),
            );
        }

        if let Some(url) = found.meeting_url.as_ref().filter(|url| !url.is_empty()) {
            object.insert("meetingUrl".into(), json!(url));
        }
    }

    value
}
