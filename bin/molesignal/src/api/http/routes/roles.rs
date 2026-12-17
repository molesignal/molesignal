// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! IAM role catalog CRUD.

use axum::{
    Extension, Json, Router,
    extract::{Path, State},
    routing::get,
};
use domain::iam::{IamContext, IamScope, permission};
use kernel::{Error, Result, ids::Id, time::TimestampMicros};
use postgres::repositories::iam::roles::{IamRole, RoleUsage};
use serde::{Deserialize, Serialize};

use super::iam::grant_limit;
use crate::api::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/roles", get(list).post(create))
        .route("/roles/{id}", axum::routing::patch(update).delete(delete))
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RoleResp {
    id: String,
    key: String,
    name: String,
    description: String,
    builtin: bool,
    role_type: String,
    scope: String,
    /// The role's own permissions.
    permissions: Vec<String>,
    /// The permission policies it attaches.
    policy_ids: Vec<String>,
    /// Its own permissions and those of its policies.
    effective_permissions: Vec<String>,
    usage: RoleUsageResp,
    created_at: i64,
    updated_at: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RoleUsageResp {
    memberships: i64,
    service_accounts: i64,
    invitations: i64,
    bindings: i64,
    total: i64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateReq {
    key: String,
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    permissions: Vec<String>,
    #[serde(default)]
    policy_ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateReq {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    permissions: Vec<String>,
    #[serde(default)]
    policy_ids: Vec<String>,
}

fn usage_resp(usage: RoleUsage) -> RoleUsageResp {
    RoleUsageResp {
        memberships: usage.memberships,
        service_accounts: usage.service_accounts,
        invitations: usage.invitations,
        bindings: usage.bindings,
        total: usage.total(),
    }
}

fn to_resp(role: IamRole, usage: RoleUsage) -> RoleResp {
    RoleResp {
        id: role.id.0,
        key: role.key,
        name: role.name,
        description: role.description,
        builtin: role.builtin,
        role_type: role.role_type,
        scope: role.scope,
        permissions: role.permissions,
        policy_ids: role.policy_ids.into_iter().map(|id| id.0).collect(),
        effective_permissions: role.effective_permissions,
        usage: usage_resp(usage),
        created_at: role.created_at.0,
        updated_at: role.updated_at.0,
    }
}

#[permission(any("iam.roles.read", "sys.administrators.read"))]
async fn list(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
) -> Result<Json<Vec<RoleResp>>> {
    state.iam.roles.ensure_builtin_roles(&ctx.org_id).await?;

    Ok(Json(
        state
            .iam
            .roles
            .list_with_usage(&ctx.org_id)
            .await?
            .into_iter()
            .map(|entry| to_resp(entry.role, entry.usage))
            .collect(),
    ))
}

#[permission(any("iam.roles.manage", "sys.administrators.manage"))]
async fn create(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Json(req): Json<CreateReq>,
) -> Result<Json<RoleResp>> {
    state.iam.roles.ensure_builtin_roles(&ctx.org_id).await?;
    let key = normalize_key(&req.key)?;

    if state
        .iam
        .roles
        .list(&ctx.org_id)
        .await?
        .iter()
        .any(|role| role.key == key)
    {
        return Err(Error::conflict("role key already exists"));
    }

    let name = normalize_name(&req.name)?;
    let permissions = normalize_permissions(req.permissions);
    let policy_ids = req.policy_ids.into_iter().map(Id).collect::<Vec<_>>();
    let granted = granted_by(&state, &ctx.org_id, &permissions, &policy_ids).await?;
    grant_limit::require_held(&ctx, &granted)?;
    let now = TimestampMicros::now();

    // A role holds the permissions of the session it is made in: the platform organization's
    // roles the platform's, and any other organization's its own.
    let scope = match ctx.scope {
        IamScope::System => "platform",
        IamScope::Organization | IamScope::ApiToken => "organization",
    };

    let role = IamRole {
        id: Id::new(),
        org_id: ctx.org_id.clone(),
        key,
        name,
        description: req.description.trim().to_string(),
        builtin: false,
        role_type: scope.into(),
        scope: scope.into(),
        permissions,
        policy_ids,
        effective_permissions: Vec::new(),
        created_at: now,
        updated_at: now,
    };

    let saved = state.iam.roles.create(role).await?;

    let usage = state
        .iam
        .roles
        .usage_by_key(&ctx.org_id, &saved.key)
        .await?;

    Ok(Json(to_resp(saved, usage)))
}

#[permission(any("iam.roles.manage", "sys.administrators.manage"))]
async fn update(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Path(id): Path<String>,
    Json(req): Json<UpdateReq>,
) -> Result<Json<RoleResp>> {
    state.iam.roles.ensure_builtin_roles(&ctx.org_id).await?;
    let existing = state.iam.roles.get(&ctx.org_id, &Id(id)).await?;

    if existing.builtin {
        return Err(Error::forbidden("built-in roles cannot be edited"));
    }

    // What the role already holds may stay: saving it is not handing that out again.
    let permissions = normalize_permissions(req.permissions);
    let policy_ids = req.policy_ids.into_iter().map(Id).collect::<Vec<_>>();
    let granted = granted_by(&state, &ctx.org_id, &permissions, &policy_ids).await?;

    grant_limit::require_held(
        &ctx,
        granted
            .iter()
            .filter(|permission| !existing.effective_permissions.contains(permission)),
    )?;

    let role = IamRole {
        id: existing.id,
        org_id: existing.org_id,
        key: existing.key,
        name: normalize_name(&req.name)?,
        description: req.description.trim().to_string(),
        builtin: false,
        role_type: existing.role_type,
        scope: existing.scope,
        permissions,
        policy_ids,
        effective_permissions: Vec::new(),
        created_at: existing.created_at,
        updated_at: TimestampMicros::now(),
    };

    let saved = state.iam.roles.update(role).await?;

    let usage = state
        .iam
        .roles
        .usage_by_key(&ctx.org_id, &saved.key)
        .await?;

    Ok(Json(to_resp(saved, usage)))
}

/// What a role with these permissions and policies holds.
async fn granted_by(
    state: &AppState,
    org_id: &Id,
    permissions: &[String],
    policy_ids: &[Id],
) -> Result<Vec<String>> {
    let mut granted = permissions.to_vec();

    for policy_id in policy_ids {
        let entry = state.iam.policies.get(org_id, policy_id).await?;
        granted.extend(entry.policy.permissions);
    }

    Ok(granted)
}

#[permission(any("iam.roles.delete", "sys.administrators.manage"))]
async fn delete(
    State(state): State<AppState>,
    Extension(ctx): Extension<IamContext>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>> {
    state.iam.roles.ensure_builtin_roles(&ctx.org_id).await?;
    let id = Id(id);
    let role = state.iam.roles.get(&ctx.org_id, &id).await?;

    if role.builtin {
        return Err(Error::forbidden("built-in roles cannot be deleted"));
    }

    if state
        .iam
        .sso_providers
        .list(&ctx.org_id)
        .await?
        .iter()
        .any(|provider| provider.config.references_role(&id))
    {
        return Err(Error::conflict(
            "role is referenced by an SSO provider mapping",
        ));
    }

    let usage = state.iam.roles.usage_by_key(&ctx.org_id, &role.key).await?;

    if usage.total() > 0 {
        return Err(Error::conflict(format!(
            "role is in use: memberships={}, service_accounts={}, invitations={}, bindings={}",
            usage.memberships, usage.service_accounts, usage.invitations, usage.bindings
        )));
    }

    state.iam.roles.delete(&ctx.org_id, &id).await?;
    Ok(Json(serde_json::json!({ "deleted": true })))
}

fn normalize_key(input: &str) -> Result<String> {
    let key = input.trim().to_lowercase();

    if !(2..=64).contains(&key.len()) {
        return Err(Error::invalid("role key must be 2..64 characters"));
    }

    // Parts joined by dots, as the built-in `platform.admin` and `org.viewer`.
    for part in key.split('.') {
        let mut chars = part.chars();

        let Some(first) = chars.next() else {
            return Err(Error::invalid(
                "role key parts must not be empty: no leading, trailing or double dots",
            ));
        };

        if !first.is_ascii_lowercase() {
            return Err(Error::invalid(
                "each part of a role key must start with a letter",
            ));
        }

        if !chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_') {
            return Err(Error::invalid(
                "role key can only contain lowercase letters, numbers, underscore and dots",
            ));
        }
    }

    Ok(key)
}

fn normalize_name(input: &str) -> Result<String> {
    let name = input.trim();

    if name.is_empty() {
        return Err(Error::invalid("role name must not be empty"));
    }

    if name.len() > 128 {
        return Err(Error::invalid("role name must be <= 128 characters"));
    }

    Ok(name.to_string())
}

fn normalize_permissions(input: Vec<String>) -> Vec<String> {
    let mut permissions = input
        .into_iter()
        .map(|permission| permission.trim().to_ascii_lowercase())
        .collect::<Vec<_>>();

    permissions.sort();
    permissions.dedup();
    permissions
}

#[cfg(test)]
mod tests {
    use super::normalize_key;

    #[test]
    fn role_keys_are_dot_separated_parts() {
        assert_eq!(
            normalize_key(" Org.Oncall_Lead ").unwrap(),
            "org.oncall_lead"
        );
        assert_eq!(normalize_key("platform.admin").unwrap(), "platform.admin");
        assert_eq!(normalize_key("auditor").unwrap(), "auditor");

        for invalid in ["a", ".org", "org.", "org..admin", "org.1admin", "org-admin"] {
            assert!(normalize_key(invalid).is_err(), "{invalid}");
        }
    }
}
