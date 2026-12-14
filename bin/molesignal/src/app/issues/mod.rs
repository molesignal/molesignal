// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! 问题：APM 的错误组、RUM 的 issue 和日志巡检的结论汇在一起列，能按状态、负责人与来源筛；每一项可以
//! 在工单系统里建单。三个来源各自存状态，这里只读、合并，改巡检结论的跟进，以及建单。

use std::sync::Arc;

use domain::{
    alerting::ticket::Ticket,
    issue::{
        InspectionIssueChange, IssueKind, IssueQuery, IssueRepository, IssueSummary, MAX_ISSUES,
    },
};
use kernel::{Error, Result, ids::Id, time::TimestampMicros};

use crate::app::alerting::TicketService;

pub struct IssueService {
    repository: Arc<dyn IssueRepository>,
    tickets: Arc<TicketService>,
    external_url: String,
}

impl IssueService {
    pub fn new(
        repository: Arc<dyn IssueRepository>,
        tickets: Arc<TicketService>,
        external_url: String,
    ) -> Self {
        Self {
            repository,
            tickets,
            external_url: external_url.trim().trim_end_matches('/').to_string(),
        }
    }

    /// 三个来源合起来，最近出现的在前，最多 `query.limit` 个。
    pub async fn list(&self, org_id: &Id, query: &IssueQuery) -> Result<Vec<IssueSummary>> {
        let mut query = query.clone();
        query.limit = query.limit.clamp(1, MAX_ISSUES);

        let mut issues = self.repository.list(org_id, &query).await?;
        issues.sort_by_key(|issue| std::cmp::Reverse(issue.last_seen_at.0));
        issues.truncate(usize::try_from(query.limit).unwrap_or(0));

        Ok(issues)
    }

    pub async fn get(&self, org_id: &Id, kind: IssueKind, id: &str) -> Result<IssueSummary> {
        self.repository
            .get(org_id, kind, id)
            .await?
            .ok_or_else(|| Error::not_found("issue not found"))
    }

    /// 改一条巡检结论的状态或负责人。
    pub async fn update_inspection(
        &self,
        org_id: &Id,
        inspection_id: &Id,
        change: &InspectionIssueChange,
        by: &Id,
    ) -> Result<IssueSummary> {
        change.validate()?;

        self.repository
            .update_inspection_issue(org_id, inspection_id, change, by, TimestampMicros::now())
            .await?
            .ok_or_else(|| Error::not_found("this inspection has no finding to follow"))
    }

    /// 为一项建的工单，先建的在前。
    pub async fn tickets(&self, org_id: &Id, kind: IssueKind, id: &str) -> Result<Vec<Ticket>> {
        self.tickets
            .repository()
            .list_for(org_id, kind.ticket_subject(), &Id::from_string(id))
            .await
    }

    /// 在 `connector_id` 上为一项建单；这个连接器上已经有单时返回它。
    pub async fn create_ticket(
        &self,
        org_id: &Id,
        kind: IssueKind,
        id: &str,
        connector_id: &Id,
        by: &Id,
    ) -> Result<Ticket> {
        let issue = self.get(org_id, kind, id).await?;
        let connector = self
            .tickets
            .repository()
            .get_connector(org_id, connector_id)
            .await?
            .ok_or_else(|| Error::not_found("ticket connector not found"))?;

        let draft = self
            .tickets
            .issue_draft(org_id, &issue, self.link(&issue))
            .await;

        self.tickets
            .create_for_issue(
                &connector,
                org_id,
                kind.ticket_subject(),
                &Id::from_string(id),
                &draft,
                Some(by),
            )
            .await
    }

    /// 在网页上打开这一项的地址。
    pub fn link(&self, issue: &IssueSummary) -> String {
        format!("{}{}", self.external_url, issue_path(issue))
    }
}

/// 这一项在网页上的路径：APM 错误页、RUM 错误页或巡检详情。
pub fn issue_path(issue: &IssueSummary) -> String {
    let query = |pairs: &[(&str, &str)]| {
        url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(pairs)
            .finish()
    };

    match issue.kind {
        IssueKind::ApmError => format!(
            "/apm/errors?{}",
            query(&[
                ("namespace", issue.namespace.as_deref().unwrap_or_default()),
                ("environment", &issue.scope_detail),
                ("error", &issue.id),
            ])
        ),
        IssueKind::RumError => format!(
            "/rum/errors?{}",
            query(&[("app", &issue.scope_detail), ("issue", &issue.id)])
        ),
        IssueKind::LogInspection => format!("/logs/inspections/{}", query_part(&issue.id)),
    }
}

/// 路径里的一段：只留 ID 里会出现的字符。
fn query_part(id: &str) -> String {
    id.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect()
}

#[cfg(test)]
mod tests {
    use domain::issue::IssueStatus;

    use super::*;

    fn issue(kind: IssueKind) -> IssueSummary {
        IssueSummary {
            kind,
            id: "abc-1".into(),
            title: "TypeError".into(),
            detail: String::new(),
            scope: "checkout".into(),
            scope_detail: "prod".into(),
            namespace: Some("shop".into()),
            status: IssueStatus::Open,
            assignee_id: None,
            team_id: None,
            first_seen_at: TimestampMicros(0),
            last_seen_at: TimestampMicros(0),
        }
    }

    #[test]
    fn each_kind_opens_on_its_own_page() {
        assert_eq!(
            issue_path(&issue(IssueKind::ApmError)),
            "/apm/errors?namespace=shop&environment=prod&error=abc-1"
        );
        assert_eq!(
            issue_path(&issue(IssueKind::RumError)),
            "/rum/errors?app=prod&issue=abc-1"
        );
        assert_eq!(
            issue_path(&issue(IssueKind::LogInspection)),
            "/logs/inspections/abc-1"
        );
    }
}
