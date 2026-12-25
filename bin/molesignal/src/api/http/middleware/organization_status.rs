// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! A disabled organization is closed. Every credential of it, a signed-in session or an API token,
//! answers 403 at once, except on what gets someone out of it: signing out, the account itself, the
//! list of organizations, and switching to another one.
//!
//! `auth_layer` asks it, next to what else it reads of a credential. A request on the auth whitelist
//! has no organization and passes.

use kernel::{Error, ids::Id};

use crate::app::iam::IamService;

/// Answered whatever the state of the organization: each with what lies under it.
const RECOVERY_PATHS: &[&str] = &[
    "/api/v1/auth",
    "/api/v1/healthz",
    "/api/v1/me",
    "/api/v1/instance",
    "/api/v1/iam/capabilities",
];

pub(super) fn is_recovery_path(path: &str) -> bool {
    let under = |parent: &str| {
        path.strip_prefix(parent)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    };

    if RECOVERY_PATHS.iter().any(|parent| under(parent)) || path == "/api/v1/orgs" {
        return true;
    }

    let Some(rest) = path.strip_prefix("/api/v1/orgs/") else {
        return false;
    };

    let mut segments = rest.split('/');

    matches!(
        (segments.next(), segments.next(), segments.next()),
        (Some(id), Some("select"), None) if !id.is_empty()
    )
}

/// Refuses a request to `path` when `organization` is disabled or gone.
pub(super) async fn refuse_closed(
    organization: &Id,
    path: &str,
    iam: &IamService,
) -> Result<(), Error> {
    if is_recovery_path(path) {
        return Ok(());
    }

    iam.ensure_organization_access(organization).await
}

#[cfg(test)]
mod tests {
    use super::is_recovery_path;

    #[test]
    fn a_closed_organization_answers_only_what_gets_someone_out_of_it() {
        for open in [
            "/api/v1/auth/signout",
            "/api/v1/me",
            "/api/v1/me/profile",
            "/api/v1/iam/capabilities",
            "/api/v1/instance",
            "/api/v1/orgs",
            "/api/v1/orgs/tenant-a/select",
        ] {
            assert!(is_recovery_path(open), "{open}");
        }

        for closed in [
            "/api/v1/dashboards",
            "/api/v1/mcp",
            "/api/v1/mechanics",
            "/api/v1/orgs/tenant-a",
            "/api/v1/orgs/tenant-a/status",
            "/api/v1/orgs/tenant-a/select/extra",
            "/api/v1/orgs//select",
            "/api/v1/iam/role-bindings",
        ] {
            assert!(!is_recovery_path(closed), "{closed}");
        }
    }
}
