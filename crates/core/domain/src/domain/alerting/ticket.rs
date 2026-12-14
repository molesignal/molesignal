// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! 工单：把事件同步到 Jira、ServiceNow、飞书项目（Meegle）、GitHub Issues、GitLab Issues 或 Linear。
//!
//! - 连接器存站点、凭证（加密）、建单用的项目与类型、严重度到优先级的映射，以及解决事件时怎么
//!   流转、哪些状态算完结。
//! - 什么时候建单：事件上手动建；自动规则（标签条件同路由规则，加最低严重度）；宣布重大事件时；
//!   复盘改进项一项一单。
//! - 回传：每 5 分钟轮询关联中的工单，Jira 也可以配 Webhook。工单完结时默认不解决事件，连接器上可开。
//!   哪些状态算完结：Jira 看状态类别，飞书项目和 ServiceNow 看连接器上列的状态，GitHub 与 GitLab 看
//!   关没关，Linear 看状态类型（已完成或已取消）。
//! - 各系统的设置在子模块里，`TicketConnector` 按系统读出、校验。

mod github;
mod gitlab;
mod jira;
mod linear;
mod meegle;
mod servicenow;

use std::collections::BTreeMap;

use async_trait::async_trait;
use kernel::{Error, Result, ids::Id, time::TimestampMicros};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use self::{
    github::{GITHUB_API_URL, GitHubSettings},
    gitlab::{GITLAB_SITE_URL, GitLabIssueType, GitLabSettings},
    jira::{JiraDeployment, JiraSettings},
    linear::{LINEAR_API_URL, LinearSettings, linear_priority},
    meegle::{MEEGLE_SITES, MeegleSettings, MeegleSite},
    servicenow::{ServiceNowAuth, ServiceNowSettings, servicenow_impact_and_urgency},
};
use super::{
    incident::{Incident, Severity},
    routing::{LabelCondition, conditions_hold, validate_label_conditions},
};

/// 关联中的工单多久同步一次。
pub const TICKET_SYNC_INTERVAL_MICROS: i64 = 5 * 60 * 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TicketSystem {
    Jira,
    Meegle,
    Servicenow,
    Github,
    Gitlab,
    Linear,
}

impl TicketSystem {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Jira => "jira",
            Self::Meegle => "meegle",
            Self::Servicenow => "servicenow",
            Self::Github => "github",
            Self::Gitlab => "gitlab",
            Self::Linear => "linear",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "jira" => Ok(Self::Jira),
            "meegle" => Ok(Self::Meegle),
            "servicenow" => Ok(Self::Servicenow),
            "github" => Ok(Self::Github),
            "gitlab" => Ok(Self::Gitlab),
            "linear" => Ok(Self::Linear),
            other => Err(Error::invalid(format!("unknown ticket system `{other}`"))),
        }
    }
}

/// 自动建单：事件标签满足条件、严重度不低于下限时建一张单。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TicketAutoRule {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub conditions: Vec<LabelCondition>,
    #[serde(default)]
    pub min_severity: Option<Severity>,
}

impl TicketAutoRule {
    pub fn matches(&self, incident: &Incident) -> bool {
        self.enabled
            && self
                .min_severity
                .is_none_or(|floor| incident.severity >= floor)
            && conditions_hold(&self.conditions, &incident.labels)
    }
}

/// 事件上的变化写不写成工单评论。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketComments {
    #[serde(default)]
    pub acknowledged: bool,
    #[serde(default)]
    pub resolved: bool,
    #[serde(default)]
    pub notes: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TicketConnector {
    pub id: Id,
    pub org_id: Id,
    pub name: String,
    pub system: TicketSystem,
    /// 不是秘密的设置：站点、项目、类型、映射、流转（见 `JiraSettings`、`MeegleSettings`）。
    pub settings: Value,
    /// 秘密：Jira 的 API Token / PAT 与 Webhook 密钥，飞书项目的插件密钥，ServiceNow 的密码、客户端密钥或
    /// API Key，GitHub 与 GitLab 的访问令牌（`apiToken`），Linear 的 API Key。读出来给页面时不带。
    #[serde(default, skip_serializing)]
    pub secrets: BTreeMap<String, String>,
    /// 页面上看哪些秘密已经设了。
    #[serde(default)]
    pub secrets_set: Vec<String>,
    #[serde(default)]
    pub comments: TicketComments,
    /// 解决事件时把工单流转到完结。
    #[serde(default)]
    pub transition_on_resolve: bool,
    /// 工单完结时解决事件。
    #[serde(default)]
    pub resolve_incident_when_done: bool,
    #[serde(default)]
    pub auto: TicketAutoRule,
    /// 宣布重大事件时建单。
    #[serde(default)]
    pub on_major_incident: bool,
    pub enabled: bool,
    pub created_at: TimestampMicros,
    pub updated_at: TimestampMicros,
}

impl TicketConnector {
    pub fn jira(&self) -> Result<JiraSettings> {
        self.settings_as("Jira")
    }

    pub fn meegle(&self) -> Result<MeegleSettings> {
        self.settings_as("Meegle")
    }

    pub fn servicenow(&self) -> Result<ServiceNowSettings> {
        self.settings_as("ServiceNow")
    }

    pub fn github(&self) -> Result<GitHubSettings> {
        self.settings_as("GitHub")
    }

    pub fn gitlab(&self) -> Result<GitLabSettings> {
        self.settings_as("GitLab")
    }

    pub fn linear(&self) -> Result<LinearSettings> {
        self.settings_as("Linear")
    }

    fn settings_as<T: serde::de::DeserializeOwned>(&self, system: &str) -> Result<T> {
        serde_json::from_value(self.settings.clone())
            .map_err(|error| Error::invalid(format!("{system} settings: {error}")))
    }

    pub fn secret(&self, key: &str) -> Option<&str> {
        self.secrets
            .get(key)
            .map(String::as_str)
            .filter(|value| !value.trim().is_empty())
    }

    /// 这个连接器一定要设的秘密，和没设时怎么说。
    pub fn required_secret(&self) -> Result<(&'static str, &'static str)> {
        Ok(match self.system {
            TicketSystem::Jira => (
                "apiToken",
                "Jira needs an API token (Cloud) or a personal access token (Data Center)",
            ),
            TicketSystem::Meegle => ("pluginSecret", "Meegle needs the plugin secret"),
            TicketSystem::Servicenow => match self.servicenow()?.required_secret() {
                "password" => (
                    "password",
                    "ServiceNow basic authentication needs the password",
                ),
                "clientSecret" => ("clientSecret", "ServiceNow OAuth needs the client secret"),
                _ => ("apiKey", "ServiceNow needs the API key"),
            },
            TicketSystem::Github => ("apiToken", "GitHub needs an access token"),
            TicketSystem::Gitlab => ("apiToken", "GitLab needs an access token"),
            TicketSystem::Linear => ("apiKey", "Linear needs an API key"),
        })
    }

    /// 名字、站点与系统要的字段都在；设置按校验后的样子写回。
    pub fn validate(&mut self) -> Result<()> {
        self.name = self.name.trim().to_string();

        if self.name.is_empty() || self.name.chars().count() > 120 {
            return Err(Error::invalid("a connector's name has 1 to 120 characters"));
        }

        validate_label_conditions(&self.auto.conditions)?;

        self.settings = match self.system {
            TicketSystem::Jira => {
                let mut jira = self.jira()?;
                jira.validate()?;
                settings_value(jira)?
            }
            TicketSystem::Meegle => {
                let meegle = self.meegle()?;
                meegle.validate()?;
                settings_value(meegle)?
            }
            TicketSystem::Servicenow => {
                let mut servicenow = self.servicenow()?;
                servicenow.validate()?;
                settings_value(servicenow)?
            }
            TicketSystem::Github => {
                let mut github = self.github()?;
                github.validate()?;
                settings_value(github)?
            }
            TicketSystem::Gitlab => {
                let mut gitlab = self.gitlab()?;
                gitlab.validate()?;
                settings_value(gitlab)?
            }
            TicketSystem::Linear => {
                let mut linear = self.linear()?;
                linear.validate()?;
                settings_value(linear)?
            }
        };

        Ok(())
    }
}

fn settings_value(settings: impl Serialize) -> Result<Value> {
    serde_json::to_value(settings)
        .map_err(|error| Error::internal(format!("ticket connector settings: {error}")))
}

/// 名字列表：去掉首尾空白，丢掉空的和重复的，不超过 `max` 个、每个不超过 `max_chars` 个字。
fn names(values: Vec<String>, what: &str, max: usize, max_chars: usize) -> Result<Vec<String>> {
    let mut kept: Vec<String> = Vec::new();

    for value in values {
        let value = value.trim().to_string();

        if value.is_empty() || kept.contains(&value) {
            continue;
        }

        if value.chars().count() > max_chars {
            return Err(Error::invalid(format!(
                "a {what} has at most {max_chars} characters: `{value}` is longer"
            )));
        }

        kept.push(value);
    }

    if kept.len() > max {
        return Err(Error::invalid(format!("at most {max} {what}s")));
    }

    Ok(kept)
}

/// 优先级映射：丢掉值是空的。
fn mapped(priorities: BTreeMap<String, String>) -> BTreeMap<String, String> {
    priorities
        .into_iter()
        .map(|(key, value)| (key, value.trim().to_string()))
        .filter(|(_, value)| !value.is_empty())
        .collect()
}

/// 站点地址：https 开头，去掉结尾的斜杠。
fn site(url: &str) -> Result<String> {
    let url = url.trim().trim_end_matches('/');

    if !url.to_ascii_lowercase().starts_with("https://") {
        return Err(Error::invalid("the site address starts with https://"));
    }

    Ok(url.to_string())
}

/// 工单挂在什么上：一个事件，或「问题」里的一项。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TicketSubject {
    Incident,
    ApmError,
    RumError,
    LogInspection,
}

impl TicketSubject {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Incident => "incident",
            Self::ApmError => "apm_error",
            Self::RumError => "rum_error",
            Self::LogInspection => "log_inspection",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "incident" => Ok(Self::Incident),
            "apm_error" => Ok(Self::ApmError),
            "rum_error" => Ok(Self::RumError),
            "log_inspection" => Ok(Self::LogInspection),
            other => Err(Error::invalid(format!("unknown ticket subject `{other}`"))),
        }
    }
}

/// 在工单系统里建的一张单。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Ticket {
    pub id: Id,
    pub org_id: Id,
    pub subject_kind: TicketSubject,
    /// 事件 ID、APM 错误组的指纹、RUM issue 的 ID 或日志巡检的 ID。
    pub subject_id: Id,
    pub connector_id: Id,
    pub system: TicketSystem,
    /// Jira 的 issue ID、飞书项目的工作项 ID、ServiceNow 的 `sys_id`、GitHub 与 GitLab 的 issue 编号、
    /// Linear 的 issue ID。
    pub external_id: String,
    /// Jira 的 issue key（如 `OPS-42`）、ServiceNow 的编号（如 `INC0010042`）、GitHub 与 GitLab 的
    /// `仓库#编号`、Linear 的编号；飞书项目同 ID。
    pub external_key: String,
    pub url: String,
    /// 工单现在的状态名。
    #[serde(default)]
    pub status: String,
    pub done: bool,
    /// 上次同步时事件的状态，看出事件从那以后有没有被确认、解决；问题上的单不用。
    #[serde(default)]
    pub incident_status: String,
    pub created_by: Option<Id>,
    pub created_at: TimestampMicros,
    pub synced_at: TimestampMicros,
    #[serde(default)]
    pub last_error: String,
    /// 为复盘改进项建的单：不跟着事件写评论、流转。
    #[serde(default)]
    pub action_item_id: Option<Id>,
}

impl Ticket {
    /// 挂在事件上时是那个事件。
    pub fn incident_id(&self) -> Option<&Id> {
        (self.subject_kind == TicketSubject::Incident).then_some(&self.subject_id)
    }

    /// 跟着事件写评论、流转、解决事件的单：挂在事件上、不是为复盘改进项建的。
    pub fn follows_incident(&self) -> bool {
        self.subject_kind == TicketSubject::Incident && self.action_item_id.is_none()
    }
}

#[async_trait]
pub trait TicketRepository: Send + Sync {
    async fn list_connectors(&self, org_id: &Id) -> Result<Vec<TicketConnector>>;
    /// 带着秘密读出。
    async fn get_connector(&self, org_id: &Id, id: &Id) -> Result<Option<TicketConnector>>;
    /// Jira Webhook 进来时按地址里的连接器 ID 找，带着秘密。
    async fn find_connector(&self, id: &Id) -> Result<Option<TicketConnector>>;
    async fn save_connector(&self, connector: TicketConnector) -> Result<TicketConnector>;
    async fn delete_connector(&self, org_id: &Id, id: &Id) -> Result<bool>;

    async fn create_ticket(&self, ticket: Ticket) -> Result<Ticket>;
    async fn update_ticket(&self, ticket: Ticket) -> Result<Ticket>;
    /// 挂在一个事件或一个问题上的单，先建的在前。
    async fn list_for(
        &self,
        org_id: &Id,
        subject_kind: TicketSubject,
        subject_id: &Id,
    ) -> Result<Vec<Ticket>>;

    async fn list_for_incident(&self, org_id: &Id, incident_id: &Id) -> Result<Vec<Ticket>> {
        self.list_for(org_id, TicketSubject::Incident, incident_id)
            .await
    }

    /// 没完结、上次同步早于 `before` 的。
    async fn due_for_sync(&self, before: TimestampMicros, limit: i64) -> Result<Vec<Ticket>>;
    async fn find_by_external(
        &self,
        connector_id: &Id,
        external_key: &str,
    ) -> Result<Option<Ticket>>;
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::domain::alerting::routing::ConditionOperator;

    fn connector(system: TicketSystem, settings: Value) -> TicketConnector {
        TicketConnector {
            id: Id::from_string("tc-1"),
            org_id: Id::from_string("org-1"),
            name: " Ops Jira ".into(),
            system,
            settings,
            secrets: BTreeMap::new(),
            secrets_set: Vec::new(),
            comments: TicketComments::default(),
            transition_on_resolve: false,
            resolve_incident_when_done: false,
            auto: TicketAutoRule::default(),
            on_major_incident: false,
            enabled: true,
            created_at: TimestampMicros(0),
            updated_at: TimestampMicros(0),
        }
    }

    #[test]
    fn jira_needs_its_project_and_a_secure_site() {
        let mut fine = connector(
            TicketSystem::Jira,
            json!({"siteUrl": "https://acme.atlassian.net/", "email": "ops@acme.com", "projectKey": "OPS", "issueType": "Incident"}),
        );
        assert!(fine.validate().is_ok());
        assert_eq!(fine.name, "Ops Jira");
        assert_eq!(fine.jira().unwrap().site_url, "https://acme.atlassian.net");

        let mut http = connector(
            TicketSystem::Jira,
            json!({"siteUrl": "http://jira.local", "email": "ops@acme.com", "projectKey": "OPS", "issueType": "Bug"}),
        );
        assert!(http.validate().is_err());

        let mut no_email = connector(
            TicketSystem::Jira,
            json!({"siteUrl": "https://acme.atlassian.net", "projectKey": "OPS", "issueType": "Bug"}),
        );
        assert!(no_email.validate().is_err());
    }

    #[test]
    fn meegle_names_its_plugin_space_and_type() {
        let mut fine = connector(
            TicketSystem::Meegle,
            json!({"site": "feishu", "pluginId": "MII_1", "userKey": "u1", "projectKey": "ops", "workItemTypeKey": "issue"}),
        );
        assert!(fine.validate().is_ok());

        let mut missing = connector(
            TicketSystem::Meegle,
            json!({"site": "feishu", "pluginId": "MII_1", "userKey": "", "projectKey": "ops", "workItemTypeKey": "issue"}),
        );
        assert!(missing.validate().is_err());
    }

    #[test]
    fn servicenow_priorities_are_impact_and_urgency() {
        let with = |priorities: Value| {
            let mut fine = connector(
                TicketSystem::Servicenow,
                json!({"instanceUrl": "https://acme.service-now.com", "username": "svc", "priorities": priorities}),
            );

            fine.secrets.insert("password".into(), "p".into());
            fine
        };

        let mut fine = with(json!({"critical": "1/1", "error": " 2 / 1 ", "P1": "3", "info": " "}));

        assert!(fine.validate().is_ok());
        assert!(!fine.servicenow().unwrap().priorities.contains_key("info"));

        for wrong in ["urgent", "1/", "/2", "1/high", "1/2/3"] {
            assert!(
                with(json!({"critical": wrong})).validate().is_err(),
                "{wrong}"
            );
        }

        assert_eq!(
            servicenow_impact_and_urgency(" 2 / 1 "),
            Some(("2".into(), "1".into()))
        );
        assert_eq!(
            servicenow_impact_and_urgency(" 3 "),
            Some(("3".into(), "3".into()))
        );
        assert_eq!(servicenow_impact_and_urgency(""), None);
    }

    #[test]
    fn servicenow_needs_a_secure_instance_and_what_its_authentication_uses() {
        let mut fine = connector(
            TicketSystem::Servicenow,
            json!({"instanceUrl": "https://acme.service-now.com/", "username": "molesignal"}),
        );
        assert!(fine.validate().is_ok());

        let settings = fine.servicenow().unwrap();
        assert_eq!(settings.instance_url, "https://acme.service-now.com");
        assert_eq!(settings.table, "incident");
        assert_eq!(settings.done_states, vec!["6", "7", "8"]);
        assert_eq!(settings.resolve_state, "6");
        assert_eq!(settings.required_secret(), "password");

        let mut plain = connector(
            TicketSystem::Servicenow,
            json!({"instanceUrl": "http://acme.local", "username": "u"}),
        );
        assert!(plain.validate().is_err());

        let mut no_user = connector(
            TicketSystem::Servicenow,
            json!({"instanceUrl": "https://acme.service-now.com"}),
        );
        assert!(no_user.validate().is_err());

        let mut no_client = connector(
            TicketSystem::Servicenow,
            json!({"instanceUrl": "https://acme.service-now.com", "auth": "oauth"}),
        );
        assert!(no_client.validate().is_err());

        let mut bad_table = connector(
            TicketSystem::Servicenow,
            json!({"instanceUrl": "https://acme.service-now.com", "username": "u", "table": "incident?x=1"}),
        );
        assert!(bad_table.validate().is_err());

        let mut empty_done = connector(
            TicketSystem::Servicenow,
            json!({"instanceUrl": "https://acme.service-now.com", "auth": "api_key", "doneStates": [" "]}),
        );
        assert!(empty_done.validate().is_ok());
        assert_eq!(empty_done.servicenow().unwrap().done_states.len(), 3);
        assert_eq!(empty_done.servicenow().unwrap().required_secret(), "apiKey");
    }

    #[test]
    fn github_needs_a_repository_and_defaults_to_github_com() {
        let mut fine = connector(
            TicketSystem::Github,
            json!({"owner": " acme ", "repo": "ops.runbooks", "labels": [" incident ", "", "incident"], "priorities": {"critical": "sev1", "info": " "}}),
        );
        assert!(fine.validate().is_ok());

        let settings = fine.github().unwrap();
        assert_eq!(settings.api_url, GITHUB_API_URL);
        assert_eq!(settings.repository_path(), "/repos/acme/ops.runbooks");
        assert_eq!(settings.labels, vec!["incident"]);
        assert!(!settings.priorities.contains_key("info"));

        let mut enterprise = connector(
            TicketSystem::Github,
            json!({"apiUrl": "https://ghe.acme.com/api/v3/", "owner": "acme", "repo": "ops"}),
        );
        assert!(enterprise.validate().is_ok());
        assert_eq!(
            enterprise.github().unwrap().api_url,
            "https://ghe.acme.com/api/v3"
        );

        for (owner, repo) in [("acme", ""), ("ac/me", "ops"), ("acme", "ops?x=1")] {
            let mut wrong = connector(TicketSystem::Github, json!({"owner": owner, "repo": repo}));
            assert!(wrong.validate().is_err(), "{owner}/{repo}");
        }
    }

    #[test]
    fn gitlab_needs_a_project_and_labels_without_commas() {
        let mut fine = connector(
            TicketSystem::Gitlab,
            json!({"project": "/platform/ops/", "issueType": "incident"}),
        );
        assert!(fine.validate().is_ok());

        let settings = fine.gitlab().unwrap();
        assert_eq!(settings.site_url, GITLAB_SITE_URL);
        assert_eq!(settings.issue_type, GitLabIssueType::Incident);
        assert_eq!(
            settings.project_path(),
            "https://gitlab.com/api/v4/projects/platform%2Fops"
        );

        let mut comma = connector(
            TicketSystem::Gitlab,
            json!({"project": "42", "priorities": {"critical": "priority::1,urgent"}}),
        );
        assert!(comma.validate().is_err());

        let mut plain = connector(
            TicketSystem::Gitlab,
            json!({"siteUrl": "http://gitlab.local", "project": "ops"}),
        );
        assert!(plain.validate().is_err());
    }

    #[test]
    fn linear_needs_its_team_and_priorities_from_one_to_four() {
        let mut fine = connector(
            TicketSystem::Linear,
            json!({"teamKey": " OPS ", "priorities": {"critical": "1", "P2": " 2 ", "info": ""}}),
        );
        assert!(fine.validate().is_ok());

        let settings = fine.linear().unwrap();
        assert_eq!(settings.team_key, "OPS");
        assert_eq!(settings.priorities.len(), 2);
        assert_eq!(fine.required_secret().unwrap().0, "apiKey");

        for wrong in ["0", "5", "urgent"] {
            let mut connector = connector(
                TicketSystem::Linear,
                json!({"teamKey": "OPS", "priorities": {"critical": wrong}}),
            );
            assert!(connector.validate().is_err(), "{wrong}");
        }

        let mut no_team = connector(TicketSystem::Linear, json!({"teamKey": "O-PS"}));
        assert!(no_team.validate().is_err());
    }

    #[test]
    fn an_auto_rule_needs_its_labels_and_severity() {
        let rule = TicketAutoRule {
            enabled: true,
            conditions: vec![LabelCondition {
                key: "service".into(),
                operator: ConditionOperator::Equals,
                values: vec!["checkout".into()],
            }],
            min_severity: Some(Severity::Error),
        };

        let mut labels = BTreeMap::new();
        labels.insert("service".to_string(), "checkout".to_string());

        let incident = |severity: Severity, labels: BTreeMap<String, String>| Incident {
            id: Id::from_string("inc-1"),
            org_id: Id::from_string("org-1"),
            rule_id: Id::from_string("rule-1"),
            escalation_policy_id: Id::from_string("default"),
            status: crate::domain::alerting::incident::IncidentStatus::Open,
            severity,
            summary: "Checkout errors".into(),
            fingerprint: "fp".into(),
            current_step: 0,
            current_loop: 0,
            current_step_started_at: TimestampMicros(0),
            assignees: Vec::new(),
            labels,
            annotations: BTreeMap::new(),
            trace_ids: Vec::new(),
            host_ids: Vec::new(),
            affected_services: Vec::new(),
            triggering_query: None,
            created_at: TimestampMicros(0),
            acknowledged_at: None,
            acknowledged_by: None,
            resolved_at: None,
            resolved_by: None,
            team_id: None,
            routing: None,
            handling: Default::default(),
            revision: 0,
        };

        assert!(rule.matches(&incident(Severity::Critical, labels.clone())));
        assert!(!rule.matches(&incident(Severity::Warning, labels.clone())));
        assert!(!rule.matches(&incident(Severity::Critical, BTreeMap::new())));
        assert!(
            !TicketAutoRule {
                enabled: false,
                ..rule
            }
            .matches(&incident(Severity::Critical, labels))
        );
    }
}
