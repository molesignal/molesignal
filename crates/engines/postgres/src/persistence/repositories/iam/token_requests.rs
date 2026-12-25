// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! What a request with an API token rests on, read for every request it makes.
//!
//! A token carries no role. Its scope is a permission policy, which it follows as the policy
//! changes, a list fixed when it was issued, or neither, which leaves its principal's access
//! whole. The principal of a service-account token is the account: its role
//! is read here with the token, so a role change reaches the account's tokens at once.

use std::collections::BTreeSet;

use domain::iam::access::{IamTokenGrant, IamTokenOwner, IamTokenRequest, IamVersions};
use kernel::{Result, ids::Id, time::TimestampMicros};
use sqlx::{PgPool, Row, postgres::PgRow};

use super::{
    super::{sqlx_err, users::user_status},
    version,
};

/// One statement for all of it: each table is read by its key, and a request waits for the database
/// once. Only a token that may still authenticate has a grant: not revoked, not expired, and, for a
/// service-account token, bound to an enabled account that still exists.
pub(super) async fn token_request(
    pool: &PgPool,
    organization_id: &Id,
    token_id: &Id,
    user_id: &Id,
    now: TimestampMicros,
) -> Result<IamTokenRequest> {
    let row = sqlx::query(
        "SELECT COALESCE(organization.iam_policy_version, 1) AS policy_version,
                permissions.version AS permission_catalog_version,
                routes.version AS route_catalog_version,
                organization.deleted_at IS NOT NULL AS organization_deleted,
                organization.disabled AS organization_disabled,
                owner.disabled AS owner_disabled,
                owner.status AS owner_status,
                token.id AS token_id,
                token.policy_id,
                token.permissions,
                policy.permissions AS policy_permissions,
                token.service_account_id,
                account.role_id AS service_account_role_id
           FROM iam_catalog_versions permissions
           JOIN iam_catalog_versions routes
             ON routes.catalog_key = 'routes'
      LEFT JOIN organizations organization
             ON organization.id = $1
      LEFT JOIN users owner
             ON owner.id = $3
      LEFT JOIN api_tokens token
             ON token.org_id = $1
            AND token.id = $2
            AND NOT token.revoked
            AND (token.expires_at IS NULL OR token.expires_at > $4)
      LEFT JOIN iam_policies policy
             ON policy.id = token.policy_id
      LEFT JOIN service_accounts account
             ON account.org_id = token.org_id
            AND account.id = token.service_account_id
            AND NOT account.disabled
            AND account.deleted_at IS NULL
          WHERE permissions.catalog_key = 'permissions'",
    )
    .bind(&organization_id.0)
    .bind(&token_id.0)
    .bind(&user_id.0)
    .bind(now)
    .fetch_one(pool)
    .await
    .map_err(sqlx_err)?;

    let versions = IamVersions {
        policy: version(row.try_get("policy_version").map_err(sqlx_err)?)?,
        permission_catalog: version(
            row.try_get("permission_catalog_version")
                .map_err(sqlx_err)?,
        )?,
        route_catalog: version(row.try_get("route_catalog_version").map_err(sqlx_err)?)?,
    };

    let deleted: bool = row.try_get("organization_deleted").map_err(sqlx_err)?;

    let disabled: Option<bool> = row.try_get("organization_disabled").map_err(sqlx_err)?;

    Ok(IamTokenRequest {
        versions,
        grant: grant(&row)?,
        owner: owner(&row)?,
        organization_disabled: disabled.filter(|_| !deleted),
    })
}

fn owner(row: &PgRow) -> Result<Option<IamTokenOwner>> {
    let disabled: Option<bool> = row.try_get("owner_disabled").map_err(sqlx_err)?;
    let status: Option<String> = row.try_get("owner_status").map_err(sqlx_err)?;

    Ok(disabled
        .zip(status)
        .map(|(disabled, status)| IamTokenOwner {
            disabled,
            status: user_status(&status),
        }))
}

fn grant(row: &PgRow) -> Result<Option<IamTokenGrant>> {
    let token: Option<String> = row.try_get("token_id").map_err(sqlx_err)?;

    if token.is_none() {
        return Ok(None);
    }

    let service_account_id: Option<String> = row.try_get("service_account_id").map_err(sqlx_err)?;
    let service_account_role_id: Option<String> =
        row.try_get("service_account_role_id").map_err(sqlx_err)?;

    if service_account_id.is_some() && service_account_role_id.is_none() {
        return Ok(None);
    }

    let policy: Option<String> = row.try_get("policy_id").map_err(sqlx_err)?;
    let listed: Option<Vec<String>> = row.try_get("permissions").map_err(sqlx_err)?;
    let policy_permissions: Option<Vec<String>> =
        row.try_get("policy_permissions").map_err(sqlx_err)?;

    let ceiling = match (policy, listed) {
        (Some(_), _) => Some(policy_permissions.unwrap_or_default()),
        (None, Some(listed)) => Some(listed),
        (None, None) => None,
    };

    Ok(Some(IamTokenGrant {
        ceiling: ceiling.map(|permissions| permissions.into_iter().collect::<BTreeSet<_>>()),
        service_account_role_id: service_account_role_id.map(Id),
    }))
}
