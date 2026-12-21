// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Versioned IAM capability snapshots and deterministic access decisions.

use std::{collections::BTreeMap, sync::Arc};

use async_trait::async_trait;
use dashmap::DashMap;
use domain::iam::{
    IamAssignedRole, IamContext, IamPlatformAdministratorRepository, IamScope,
    access::{IamPlatformGrant, IamRepository, IamTokenRequest},
    navigation::IamRouteAccess,
};
use kernel::{Result, ids::Id, time::TimestampMicros};
use serde::{Deserialize, Serialize};

mod capabilities;
mod evaluation;
#[cfg(test)]
mod platform_scope_tests;

pub use evaluation::validate_iam_conditions;

#[derive(Debug, Clone)]
pub struct IamSubject {
    pub user_id: Id,
    pub organization_id: Id,
    pub credential_token_id: Option<Id>,
    pub credential_application_id: Option<String>,
    pub credential_service_account_id: Option<Id>,
    pub scope: IamScope,
}

impl From<&IamContext> for IamSubject {
    fn from(context: &IamContext) -> Self {
        Self {
            user_id: context.user_id.clone(),
            organization_id: context.org_id.clone(),
            credential_token_id: context.credential_token_id.clone(),
            credential_application_id: context.credential_application_id.clone(),
            credential_service_account_id: context.credential_service_account_id.clone(),
            scope: context.scope,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IamCapabilitySnapshot {
    pub organization_id: String,
    pub scope: IamScope,
    pub display_role: String,
    pub roles: Vec<IamAssignedRole>,
    pub permissions: Vec<String>,
    /// Platform permissions held on named organizations only: permission to organization ids. They
    /// open pages, and a handler decides them against its target; `permissions` is what is held
    /// without any such limit.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub organization_permissions: BTreeMap<String, Vec<String>>,
    pub version: u64,
    pub route_catalog_version: u64,
    pub routes: Vec<IamRouteAccess>,
}

impl IamCapabilitySnapshot {
    pub fn has(&self, permission: &str) -> bool {
        self.permissions
            .binary_search_by(|candidate| candidate.as_str().cmp(permission))
            .is_ok()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IamAttributes {
    #[serde(default)]
    pub environment: Option<String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IamTarget {
    #[serde(default)]
    pub organization_id: Option<String>,
    pub resource_type: String,
    pub resource_id: String,
    #[serde(default)]
    pub container_type: Option<String>,
    #[serde(default)]
    pub container_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IamAccessRequest {
    pub permission: String,
    #[serde(default)]
    pub target: Option<IamTarget>,
    #[serde(default)]
    pub attributes: IamAttributes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IamDecisionReason {
    PlatformAssignment,
    RolePermission,
    ResourceRoleBinding,
    ResourceRelationship,
    CrossOrganizationGrant,
    ScopeBoundary,
    /// The API token's scope leaves the permission out, whatever its principal holds.
    CredentialScope,
    TenantIsolation,
    MissingMembership,
    ConditionMismatch,
    DefaultDeny,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IamDecision {
    pub allowed: bool,
    pub reason: IamDecisionReason,
    pub policy_version: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matched_binding_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matched_relationship_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matched_grant_ids: Vec<String>,
}

impl IamDecision {
    fn allow(reason: IamDecisionReason, policy_version: u64) -> Self {
        Self {
            allowed: true,
            reason,
            policy_version,
            matched_binding_ids: Vec::new(),
            matched_relationship_ids: Vec::new(),
            matched_grant_ids: Vec::new(),
        }
    }

    fn deny(reason: IamDecisionReason, policy_version: u64) -> Self {
        Self {
            allowed: false,
            reason,
            policy_version,
            matched_binding_ids: Vec::new(),
            matched_relationship_ids: Vec::new(),
            matched_grant_ids: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SnapshotCacheKey {
    organization_id: String,
    user_id: String,
    scope: &'static str,
    credential_token_id: Option<String>,
    credential_application_id: Option<String>,
    credential_service_account_id: Option<String>,
    version: u64,
    permission_catalog_version: u64,
    route_catalog_version: u64,
    root: bool,
    /// The platform permissions a platform session was opened with by someone who is not root.
    /// They are read from the database on every request, so a snapshot is only served again
    /// while the grant it was resolved from still stands.
    platform_grant: Option<String>,
    /// What an API token was found to allow, read again on every request like the platform
    /// grant: its ceiling and the role of its service account.
    token_grant: Option<String>,
}

pub struct IamAccessService {
    repository: Arc<dyn IamRepository>,
    iam_platform_administrators: Arc<dyn IamPlatformAdministratorRepository>,

    snapshots: DashMap<SnapshotCacheKey, Arc<IamCapabilitySnapshot>>,
}

#[async_trait]
pub trait IamContextEnricher: Send + Sync {
    async fn enrich_iam_context(&self, context: &mut IamContext) -> Result<()>;
}

#[async_trait]
impl IamContextEnricher for IamAccessService {
    async fn enrich_iam_context(&self, context: &mut IamContext) -> Result<()> {
        self.enrich_context(context).await.map(|_| ())
    }
}

impl IamAccessService {
    pub fn new(
        repository: Arc<dyn IamRepository>,
        iam_platform_administrators: Arc<dyn IamPlatformAdministratorRepository>,
    ) -> Self {
        Self {
            repository,
            iam_platform_administrators,

            snapshots: DashMap::new(),
        }
    }

    pub fn repository(&self) -> &Arc<dyn IamRepository> {
        &self.repository
    }

    /// What the user was granted in the platform organization, as of now.
    pub async fn platform_grant(&self, user_id: &Id) -> Result<IamPlatformGrant> {
        self.repository
            .platform_grant(user_id, TimestampMicros::now())
            .await
    }

    /// Whether the user holds platform permissions without being the configured root: granted in
    /// the platform organization, which such a user may enter.
    pub async fn holds_platform_permissions(&self, user_id: &Id) -> Result<bool> {
        Ok(!self.platform_grant(user_id).await?.is_empty())
    }

    /// Resolve and attach the current server-side snapshot to a request context.
    pub async fn enrich_context(&self, context: &mut IamContext) -> Result<IamCapabilitySnapshot> {
        let snapshot = self.capabilities(&IamSubject::from(&*context)).await?;
        attach(&snapshot, context);
        Ok(snapshot)
    }

    /// What the API token of `context` rests on, as of now: its owner and its organization, for the
    /// caller to check, and what [`Self::enrich_token_context`] makes the snapshot from.
    pub async fn token_context(&self, context: &IamContext) -> Result<IamTokenRequest> {
        self.token_request(&IamSubject::from(context)).await
    }

    /// [`Self::enrich_context`] for an API token of which `request` was read already.
    pub async fn enrich_token_context(
        &self,
        context: &mut IamContext,
        request: IamTokenRequest,
    ) -> Result<IamCapabilitySnapshot> {
        let subject = IamSubject::from(&*context);
        let snapshot = self.token_capabilities(&subject, request).await?;
        attach(&snapshot, context);
        Ok(snapshot)
    }
}

fn attach(snapshot: &IamCapabilitySnapshot, context: &mut IamContext) {
    context.permissions = snapshot.permissions.iter().cloned().collect();
    context.display_role = snapshot.display_role.clone();
    context.roles = snapshot.roles.clone();
    context.policy_version = snapshot.version;
}

#[cfg(test)]
mod tests {
    use domain::iam::access::{IamPrincipalType, IamRoleBinding};
    use kernel::time::TimestampMicros;
    use serde_json::Value;

    use super::*;

    #[test]
    fn bounded_conditions_reject_unknown_keys_and_match_environment_and_labels() {
        let attributes = IamAttributes {
            environment: Some("prod".into()),
            labels: BTreeMap::from([("team".into(), "sre".into())]),
        };
        assert!(evaluation::conditions_match(
            &serde_json::json!({"environment": "prod", "labels": {"team": "sre"}}),
            &attributes
        ));
        assert!(!evaluation::conditions_match(
            &serde_json::json!({"environment": "dev"}),
            &attributes
        ));
        assert!(!evaluation::conditions_match(
            &serde_json::json!({"script": "allow()"}),
            &attributes
        ));
    }

    #[test]
    fn resource_binding_is_bounded_to_declared_type_and_id() {
        let binding = IamRoleBinding {
            id: Id::from_string("b1"),
            organization_id: Id::from_string("o1"),
            role_id: Id::from_string("r1"),
            principal_type: IamPrincipalType::User,
            principal_id: Id::from_string("u1"),
            resource_type: Some("dashboard".into()),
            resource_id: Some("d1".into()),
            conditions: Value::Null,
            starts_at: None,
            expires_at: None,
            created_by: Id::from_string("u1"),
            created_at: TimestampMicros(1),
        };
        let target = IamTarget {
            organization_id: None,
            resource_type: "dashboard".into(),
            resource_id: "d1".into(),
            container_type: None,
            container_id: None,
        };
        assert!(evaluation::binding_matches_target(&binding, &target));
        assert!(!evaluation::binding_matches_target(
            &binding,
            &IamTarget {
                resource_id: "d2".into(),
                ..target
            }
        ));
    }
}
