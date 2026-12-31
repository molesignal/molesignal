// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! `GET /incidents/insights/oncall-load`：每个人的值班负担（值班时长、告警通知、夜里与周末、被吵醒的
//! 晚上，以及先接手的事件）。

use axum::{
    Extension, Json, Router,
    extract::{Query, State},
    routing::get,
};
use domain::iam::{IamContext, permission};
use kernel::{Result, ids::Id, time::TimestampMicros};
use serde::{Deserialize, Serialize};

use crate::{
    api::AppState,
    app::alerting::insights::{NIGHT_END_HOUR, NIGHT_START_HOUR, PersonLoad},
};

pub(super) fn routes() -> Router<AppState> {
    Router::new().route("/incidents/insights/oncall-load", get(get_oncall_load))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OncallLoadQuery {
    /// 往回看多久（微秒），默认 30 天，限在 1 天到 90 天。
    window: Option<i64>,
    /// 只算这个排班。
    schedule_id: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OncallLoadResponse {
    window: i64,
    night_start_hour: u32,
    night_end_hour: u32,
    people: Vec<PersonLoad>,
}

#[permission("incidents.read")]
async fn get_oncall_load(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Query(q): Query<OncallLoadQuery>,
) -> Result<Json<OncallLoadResponse>> {
    const DAY: i64 = 24 * 3600 * 1_000_000;

    let window = q.window.unwrap_or(30 * DAY).clamp(DAY, 90 * DAY);
    let now = TimestampMicros::now();
    let since = TimestampMicros(now.0 - window);
    let schedule = q
        .schedule_id
        .filter(|id| !id.is_empty())
        .map(Id::from_string);

    let people = state
        .alerting
        .insights
        .oncall_load(&ctx.org_id, since, now, schedule.as_ref())
        .await?;

    Ok(Json(OncallLoadResponse {
        window,
        night_start_hour: NIGHT_START_HOUR,
        night_end_hour: NIGHT_END_HOUR,
        people,
    }))
}
