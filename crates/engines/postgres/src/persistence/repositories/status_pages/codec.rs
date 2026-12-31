// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

use domain::status_page::{
    ComponentDependency, ComponentKind, ComponentLifecycle, ComponentStatus, ComponentVisibility,
    DependencyHealth, DependencyMode, DependencyStatus, HealthCause, IncidentImpact,
    MICROS_PER_DAY, MICROS_PER_MINUTE, PublicIncidentStatus, StatusPage, StatusPageComponent,
    StatusPageComponentStatusEvent, StatusPageIncident, StatusPageIncidentKind,
    StatusPageIncidentUpdate, StatusPageLifecycle, StatusPagePostmortem,
    StatusPagePublicationState, StatusPageVisibility,
};
use kernel::{Error, Result, ids::Id, time::TimestampMicros};
use sqlx::{Row, types::Json};

pub(super) const PAGE_COLS: &str = "id, org_id, name, slug, logo_url, brand_color,
    custom_domain, timezone, language, languages, history_days, visibility,
    delivery_retention_days, private_session_days, lifecycle, archived_at,
    purge_after,
    created_at, updated_at, slack_connector_id";

pub(super) const COMPONENT_COLS: &str = "id, org_id, status_page_id, name, description,
    status, visibility, lifecycle, position, archived_at,
    created_at, updated_at,
    dependencies, dependency_mode, dependency_notify, dependency_status, dependency_causes,
    dependency_changed_at, dependency_evaluated_at, kind, group_id";

pub(super) const COMPONENT_STATUS_EVENT_COLS: &str = "id, org_id, status_page_id,
    component_id, status, started_at, ended_at, created_at,
    notify_subscribers";

pub(super) const INCIDENT_COLS: &str = "id, org_id, status_page_id, source_incident_id,
    kind, title, impact, status, publication_state, draft_message, component_ids,
    started_at, ended_at, auto_start, reminder_minutes,
    published_at, created_at, updated_at,
    postmortem_body, postmortem_state, postmortem_published_at,
    postmortem_revised_at, postmortem_updated_at, postmortem_updated_by";

pub(super) const UPDATE_COLS: &str = "id, org_id, status_page_id, incident_id, status, message,
    created_at, next_update_at, notify_subscribers";

/// A duration column kept in whole days, as microseconds.
fn days_column(row: &sqlx::postgres::PgRow, column: &str) -> Result<i64> {
    let days: i32 = row.try_get(column).map_err(super::sqlx_err)?;

    Ok(i64::from(days) * MICROS_PER_DAY)
}

/// A duration column kept in whole minutes, as microseconds.
fn minutes_column(row: &sqlx::postgres::PgRow, column: &str) -> Result<i64> {
    let minutes: i32 = row.try_get(column).map_err(super::sqlx_err)?;

    Ok(i64::from(minutes) * MICROS_PER_MINUTE)
}

/// Microseconds as the whole days a duration column keeps; validation allows only whole days.
pub(super) fn days(micros: i64) -> i32 {
    i32::try_from(micros / MICROS_PER_DAY).unwrap_or(i32::MAX)
}

/// Microseconds as the whole minutes a duration column keeps; validation allows only whole
/// minutes.
pub(super) fn minutes(micros: i64) -> i32 {
    i32::try_from(micros / MICROS_PER_MINUTE).unwrap_or(i32::MAX)
}

pub(super) fn row_to_page(row: sqlx::postgres::PgRow) -> Result<StatusPage> {
    let visibility: String = row.try_get("visibility").map_err(super::sqlx_err)?;
    let lifecycle: String = row.try_get("lifecycle").map_err(super::sqlx_err)?;
    let language: String = row.try_get("language").map_err(super::sqlx_err)?;
    let languages = row.try_get("languages").map_err(super::sqlx_err)?;

    Ok(StatusPage {
        id: Id(row.try_get("id").map_err(super::sqlx_err)?),
        org_id: Id(row.try_get("org_id").map_err(super::sqlx_err)?),
        name: row.try_get("name").map_err(super::sqlx_err)?,
        slug: row.try_get("slug").map_err(super::sqlx_err)?,
        logo_url: row.try_get("logo_url").map_err(super::sqlx_err)?,
        brand_color: row.try_get("brand_color").map_err(super::sqlx_err)?,
        custom_domain: row.try_get("custom_domain").map_err(super::sqlx_err)?,
        timezone: row.try_get("timezone").map_err(super::sqlx_err)?,
        language,
        languages,
        history_window: days_column(&row, "history_days")?,
        delivery_retention: days_column(&row, "delivery_retention_days")?,
        private_session_lifetime: days_column(&row, "private_session_days")?,
        visibility: StatusPageVisibility::parse(&visibility).ok_or_else(|| {
            Error::internal(format!("unknown status page visibility: {visibility}"))
        })?,
        lifecycle: StatusPageLifecycle::parse(&lifecycle).ok_or_else(|| {
            Error::internal(format!("unknown status page lifecycle: {lifecycle}"))
        })?,
        archived_at: row
            .try_get::<Option<TimestampMicros>, _>("archived_at")
            .map_err(super::sqlx_err)?,
        purge_after: row
            .try_get::<Option<TimestampMicros>, _>("purge_after")
            .map_err(super::sqlx_err)?,
        created_at: row
            .try_get::<TimestampMicros, _>("created_at")
            .map_err(super::sqlx_err)?,
        updated_at: row
            .try_get::<TimestampMicros, _>("updated_at")
            .map_err(super::sqlx_err)?,
        slack_connector_id: row
            .try_get::<Option<String>, _>("slack_connector_id")
            .map_err(super::sqlx_err)?
            .map(Id),
    })
}

pub(super) fn row_to_component(row: sqlx::postgres::PgRow) -> Result<StatusPageComponent> {
    let status: String = row.try_get("status").map_err(super::sqlx_err)?;
    let visibility: String = row.try_get("visibility").map_err(super::sqlx_err)?;
    let lifecycle: String = row.try_get("lifecycle").map_err(super::sqlx_err)?;
    let kind: String = row.try_get("kind").map_err(super::sqlx_err)?;

    Ok(StatusPageComponent {
        id: Id(row.try_get("id").map_err(super::sqlx_err)?),
        org_id: Id(row.try_get("org_id").map_err(super::sqlx_err)?),
        status_page_id: Id(row.try_get("status_page_id").map_err(super::sqlx_err)?),
        name: row.try_get("name").map_err(super::sqlx_err)?,
        description: row.try_get("description").map_err(super::sqlx_err)?,
        status: ComponentStatus::parse(&status)
            .ok_or_else(|| Error::internal(format!("unknown component status: {status}")))?,
        visibility: ComponentVisibility::parse(&visibility).ok_or_else(|| {
            Error::internal(format!("unknown component visibility: {visibility}"))
        })?,
        lifecycle: ComponentLifecycle::parse(&lifecycle)
            .ok_or_else(|| Error::internal(format!("unknown component lifecycle: {lifecycle}")))?,
        position: row.try_get("position").map_err(super::sqlx_err)?,
        archived_at: row
            .try_get::<Option<TimestampMicros>, _>("archived_at")
            .map_err(super::sqlx_err)?,
        created_at: row
            .try_get::<TimestampMicros, _>("created_at")
            .map_err(super::sqlx_err)?,
        updated_at: row
            .try_get::<TimestampMicros, _>("updated_at")
            .map_err(super::sqlx_err)?,
        dependencies: row
            .try_get::<Json<Vec<ComponentDependency>>, _>("dependencies")
            .map_err(super::sqlx_err)?
            .0,
        dependency_mode: {
            let mode: String = row.try_get("dependency_mode").map_err(super::sqlx_err)?;

            DependencyMode::parse(&mode)
                .ok_or_else(|| Error::internal(format!("unknown dependency mode: {mode}")))?
        },
        dependency_notify: row.try_get("dependency_notify").map_err(super::sqlx_err)?,
        dependency_health: row_to_dependency_health(&row)?,
        kind: ComponentKind::parse(&kind)
            .ok_or_else(|| Error::internal(format!("unknown component kind: {kind}")))?,
        group_id: row
            .try_get::<Option<String>, _>("group_id")
            .map_err(super::sqlx_err)?
            .map(Id),
    })
}

fn row_to_dependency_health(row: &sqlx::postgres::PgRow) -> Result<Option<DependencyHealth>> {
    let status: Option<String> = row.try_get("dependency_status").map_err(super::sqlx_err)?;

    let Some(status) = status else {
        return Ok(None);
    };

    let micros = |column: &str| -> Result<TimestampMicros> {
        row.try_get::<Option<TimestampMicros>, _>(column)
            .map(|value| value.unwrap_or(TimestampMicros(0)))
            .map_err(super::sqlx_err)
    };

    Ok(Some(DependencyHealth {
        status: DependencyStatus::parse(&status)
            .ok_or_else(|| Error::internal(format!("unknown dependency status: {status}")))?,
        causes: row
            .try_get::<Json<Vec<HealthCause>>, _>("dependency_causes")
            .map_err(super::sqlx_err)?
            .0,
        changed_at: micros("dependency_changed_at")?,
        evaluated_at: micros("dependency_evaluated_at")?,
    }))
}

pub(super) fn row_to_component_status_event(
    row: sqlx::postgres::PgRow,
) -> Result<StatusPageComponentStatusEvent> {
    let status: String = row.try_get("status").map_err(super::sqlx_err)?;
    let ended_at: Option<i64> = row
        .try_get::<Option<TimestampMicros>, _>("ended_at")
        .map_err(super::sqlx_err)?
        .map(|t| t.0);

    Ok(StatusPageComponentStatusEvent {
        id: Id(row.try_get("id").map_err(super::sqlx_err)?),
        org_id: Id(row.try_get("org_id").map_err(super::sqlx_err)?),
        status_page_id: Id(row.try_get("status_page_id").map_err(super::sqlx_err)?),
        component_id: Id(row.try_get("component_id").map_err(super::sqlx_err)?),
        status: ComponentStatus::parse(&status)
            .ok_or_else(|| Error::internal(format!("unknown component status event: {status}")))?,
        started_at: row
            .try_get::<TimestampMicros, _>("started_at")
            .map_err(super::sqlx_err)?,
        ended_at: ended_at.map(TimestampMicros),
        created_at: row
            .try_get::<TimestampMicros, _>("created_at")
            .map_err(super::sqlx_err)?,
        notify_subscribers: row.try_get("notify_subscribers").map_err(super::sqlx_err)?,
    })
}

pub(super) fn row_to_incident(row: sqlx::postgres::PgRow) -> Result<StatusPageIncident> {
    let kind: String = row.try_get("kind").map_err(super::sqlx_err)?;
    let impact: String = row.try_get("impact").map_err(super::sqlx_err)?;
    let status: String = row.try_get("status").map_err(super::sqlx_err)?;
    let publication_state: String = row.try_get("publication_state").map_err(super::sqlx_err)?;
    let ended_at: Option<i64> = row
        .try_get::<Option<TimestampMicros>, _>("ended_at")
        .map_err(super::sqlx_err)?
        .map(|t| t.0);
    let component_ids: Vec<String> = row.try_get("component_ids").map_err(super::sqlx_err)?;

    Ok(StatusPageIncident {
        id: Id(row.try_get("id").map_err(super::sqlx_err)?),
        org_id: Id(row.try_get("org_id").map_err(super::sqlx_err)?),
        status_page_id: Id(row.try_get("status_page_id").map_err(super::sqlx_err)?),
        source_incident_id: row
            .try_get::<Option<String>, _>("source_incident_id")
            .map_err(super::sqlx_err)?
            .map(Id),
        kind: StatusPageIncidentKind::parse(&kind)
            .ok_or_else(|| Error::internal(format!("unknown status incident kind: {kind}")))?,
        title: row.try_get("title").map_err(super::sqlx_err)?,
        impact: IncidentImpact::parse(&impact)
            .ok_or_else(|| Error::internal(format!("unknown status incident impact: {impact}")))?,
        status: PublicIncidentStatus::parse(&status)
            .ok_or_else(|| Error::internal(format!("unknown public incident status: {status}")))?,
        publication_state: StatusPagePublicationState::parse(&publication_state).ok_or_else(
            || Error::internal(format!("unknown publication state: {publication_state}")),
        )?,
        draft_message: row.try_get("draft_message").map_err(super::sqlx_err)?,
        component_ids: component_ids.into_iter().map(Id).collect(),
        updates: Vec::new(),
        started_at: row
            .try_get::<TimestampMicros, _>("started_at")
            .map_err(super::sqlx_err)?,
        ended_at: ended_at.map(TimestampMicros),
        auto_start: row.try_get("auto_start").map_err(super::sqlx_err)?,
        reminder_lead_time: minutes_column(&row, "reminder_minutes")?,
        published_at: row
            .try_get::<Option<TimestampMicros>, _>("published_at")
            .map_err(super::sqlx_err)?,
        created_at: row
            .try_get::<TimestampMicros, _>("created_at")
            .map_err(super::sqlx_err)?,
        updated_at: row
            .try_get::<TimestampMicros, _>("updated_at")
            .map_err(super::sqlx_err)?,
        postmortem: row_to_postmortem(&row)?,
    })
}

fn row_to_postmortem(row: &sqlx::postgres::PgRow) -> Result<Option<StatusPagePostmortem>> {
    let state: Option<String> = row.try_get("postmortem_state").map_err(super::sqlx_err)?;

    let Some(state) = state else {
        return Ok(None);
    };

    let micros = |column: &str| -> Result<Option<TimestampMicros>> {
        row.try_get(column).map_err(super::sqlx_err)
    };

    Ok(Some(StatusPagePostmortem {
        body: row
            .try_get::<Option<String>, _>("postmortem_body")
            .map_err(super::sqlx_err)?
            .unwrap_or_default(),
        publication_state: StatusPagePublicationState::parse(&state)
            .ok_or_else(|| Error::internal(format!("unknown postmortem state: {state}")))?,
        published_at: micros("postmortem_published_at")?,
        revised_at: micros("postmortem_revised_at")?,
        updated_by: row
            .try_get::<Option<String>, _>("postmortem_updated_by")
            .map_err(super::sqlx_err)?
            .map(Id),
        updated_at: micros("postmortem_updated_at")?.unwrap_or(TimestampMicros(0)),
    }))
}

pub(super) fn row_to_update(row: sqlx::postgres::PgRow) -> Result<StatusPageIncidentUpdate> {
    let status: String = row.try_get("status").map_err(super::sqlx_err)?;

    Ok(StatusPageIncidentUpdate {
        id: Id(row.try_get("id").map_err(super::sqlx_err)?),
        org_id: Id(row.try_get("org_id").map_err(super::sqlx_err)?),
        status_page_id: Id(row.try_get("status_page_id").map_err(super::sqlx_err)?),
        incident_id: Id(row.try_get("incident_id").map_err(super::sqlx_err)?),
        status: PublicIncidentStatus::parse(&status)
            .ok_or_else(|| Error::internal(format!("unknown public incident status: {status}")))?,
        message: row.try_get("message").map_err(super::sqlx_err)?,
        created_at: row
            .try_get::<TimestampMicros, _>("created_at")
            .map_err(super::sqlx_err)?,
        next_update_at: row
            .try_get::<Option<TimestampMicros>, _>("next_update_at")
            .map_err(super::sqlx_err)?,
        notify_subscribers: row.try_get("notify_subscribers").map_err(super::sqlx_err)?,
    })
}
