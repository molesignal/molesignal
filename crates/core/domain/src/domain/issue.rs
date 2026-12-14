// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! 问题：值得有人跟进、但不必开事件叫醒值班的事，汇在一处看。
//!
//! 三个来源各自存跟进状态，这里只定统一的样子和怎么筛：
//!
//! - APM 的错误组（`apm_error_issues`）：没人动过的组没有状态，算待处理；已解决之后又出现的算回归。
//! - RUM 的 issue（`rum_issues`）：状态里本来就有回归。
//! - 日志巡检的结论（`log_inspection_issues`）：执行判出需关注、异常或未判定时打开，已解决的再被判出时
//!   重新打开，所以没有回归。
//!
//! 改状态与负责人：APM 与 RUM 走它们自己的接口，巡检走 [`IssueRepository::update_inspection_issue`]。

use async_trait::async_trait;
use kernel::{Error, Result, ids::Id, time::TimestampMicros};
use serde::{Deserialize, Serialize};

use super::alerting::ticket::TicketSubject;

/// 一次最多列多少个。
pub const MAX_ISSUES: i64 = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueKind {
    ApmError,
    RumError,
    LogInspection,
}

impl IssueKind {
    pub const ALL: [Self; 3] = [Self::ApmError, Self::RumError, Self::LogInspection];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ApmError => "apm_error",
            Self::RumError => "rum_error",
            Self::LogInspection => "log_inspection",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.as_str() == value)
            .ok_or_else(|| {
                Error::invalid("an issue kind is apm_error, rum_error or log_inspection")
            })
    }

    /// 为它建的工单挂在哪类主体上。
    pub const fn ticket_subject(self) -> TicketSubject {
        match self {
            Self::ApmError => TicketSubject::ApmError,
            Self::RumError => TicketSubject::RumError,
            Self::LogInspection => TicketSubject::LogInspection,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueStatus {
    /// 还没人看。
    Open,
    /// 有人在查。
    Investigating,
    /// 解决以后又出现了；只由来源判定，人不能设。
    Regressed,
    Resolved,
    Ignored,
}

impl IssueStatus {
    pub const ALL: [Self; 5] = [
        Self::Open,
        Self::Investigating,
        Self::Regressed,
        Self::Resolved,
        Self::Ignored,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Investigating => "investigating",
            Self::Regressed => "regressed",
            Self::Resolved => "resolved",
            Self::Ignored => "ignored",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|status| status.as_str() == value)
    }

    /// 还要人管：待处理、排查中、回归。
    pub const fn unresolved(self) -> bool {
        matches!(self, Self::Open | Self::Investigating | Self::Regressed)
    }
}

/// 按状态筛。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueStatusFilter {
    Unresolved,
    All,
    Only(IssueStatus),
}

impl IssueStatusFilter {
    pub fn parse(value: Option<&str>) -> Result<Self> {
        match value.map(str::trim).filter(|value| !value.is_empty()) {
            None | Some("unresolved") => Ok(Self::Unresolved),
            Some("all") => Ok(Self::All),
            Some(value) => IssueStatus::parse(value).map(Self::Only).ok_or_else(|| {
                Error::invalid(
                    "status is unresolved, all, open, investigating, regressed, resolved or ignored",
                )
            }),
        }
    }

    /// 算进来的状态。
    pub fn statuses(self) -> Vec<&'static str> {
        IssueStatus::ALL
            .into_iter()
            .filter(|status| match self {
                Self::Unresolved => status.unresolved(),
                Self::All => true,
                Self::Only(only) => *status == only,
            })
            .map(IssueStatus::as_str)
            .collect()
    }
}

/// 按负责人筛。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IssueHolder {
    Anyone,
    Nobody,
    Is(Id),
}

impl IssueHolder {
    /// `me` 是调用者，`none` 是没人负责，空着不限。
    pub fn parse(value: Option<&str>, me: &Id) -> Self {
        match value.map(str::trim).filter(|value| !value.is_empty()) {
            None => Self::Anyone,
            Some("none") => Self::Nobody,
            Some("me") => Self::Is(me.clone()),
            Some(id) => Self::Is(Id::from_string(id)),
        }
    }
}

#[derive(Debug, Clone)]
pub struct IssueQuery {
    pub kinds: Vec<IssueKind>,
    pub status: IssueStatusFilter,
    pub assignee: IssueHolder,
    /// 只要这之后还出现过的；空着不限。
    pub seen_since: Option<TimestampMicros>,
    pub limit: i64,
}

/// 「问题」里的一项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueSummary {
    pub kind: IssueKind,
    /// APM 错误组的指纹、RUM issue 的 ID 或日志巡检的 ID。
    pub id: String,
    /// 错误类型，或巡检的名字。
    pub title: String,
    /// 代表性的错误消息，或巡检的一句话结论。
    pub detail: String,
    /// 在哪：APM 的服务、RUM 的应用、巡检的数据流。
    pub scope: String,
    /// APM 的环境；RUM 是应用 ID，巡检是结论等级。
    pub scope_detail: String,
    /// APM 服务的命名空间；别的来源没有。
    #[serde(default)]
    pub namespace: Option<String>,
    pub status: IssueStatus,
    pub assignee_id: Option<Id>,
    pub team_id: Option<Id>,
    pub first_seen_at: TimestampMicros,
    pub last_seen_at: TimestampMicros,
}

/// 改一条巡检结论的跟进：没写的不变；负责人写 `Some(None)` 是交出去。
#[derive(Debug, Clone, Default)]
pub struct InspectionIssueChange {
    pub status: Option<IssueStatus>,
    pub assignee: Option<Option<Id>>,
}

impl InspectionIssueChange {
    pub fn validate(&self) -> Result<()> {
        if self.status == Some(IssueStatus::Regressed) {
            return Err(Error::invalid(
                "an inspection finding opens again by itself; it cannot be set to regressed",
            ));
        }

        Ok(())
    }
}

#[async_trait]
pub trait IssueRepository: Send + Sync {
    /// 满足条件的问题，最近出现的在前，每个来源最多 `limit` 个（调用方合起来再截）。
    async fn list(&self, org_id: &Id, query: &IssueQuery) -> Result<Vec<IssueSummary>>;

    async fn get(&self, org_id: &Id, kind: IssueKind, id: &str) -> Result<Option<IssueSummary>>;

    /// 改一条巡检结论的跟进；这条巡检没有被判出过时返回 `None`。
    async fn update_inspection_issue(
        &self,
        org_id: &Id,
        inspection_id: &Id,
        change: &InspectionIssueChange,
        by: &Id,
        at: TimestampMicros,
    ) -> Result<Option<IssueSummary>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unresolved_means_someone_still_has_to_act() {
        assert_eq!(
            IssueStatusFilter::parse(None).unwrap().statuses(),
            vec!["open", "investigating", "regressed"]
        );
        assert_eq!(
            IssueStatusFilter::parse(Some("ignored"))
                .unwrap()
                .statuses(),
            vec!["ignored"]
        );
        assert_eq!(
            IssueStatusFilter::parse(Some("all"))
                .unwrap()
                .statuses()
                .len(),
            5
        );
        assert!(IssueStatusFilter::parse(Some("closed")).is_err());
    }

    #[test]
    fn me_is_the_caller_and_none_is_nobody() {
        let me = Id::from_string("u-1");

        assert_eq!(
            IssueHolder::parse(Some("me"), &me),
            IssueHolder::Is(me.clone())
        );
        assert_eq!(IssueHolder::parse(Some("none"), &me), IssueHolder::Nobody);
        assert_eq!(IssueHolder::parse(Some(" "), &me), IssueHolder::Anyone);
        assert_eq!(
            IssueHolder::parse(Some("u-2"), &me),
            IssueHolder::Is(Id::from_string("u-2"))
        );
    }

    #[test]
    fn an_inspection_finding_is_never_set_to_regressed() {
        let change = InspectionIssueChange {
            status: Some(IssueStatus::Regressed),
            assignee: None,
        };

        assert!(change.validate().is_err());
        assert!(InspectionIssueChange::default().validate().is_ok());
        assert_eq!(IssueKind::parse("rum_error").unwrap(), IssueKind::RumError);
        assert_eq!(
            IssueKind::LogInspection.ticket_subject(),
            TicketSubject::LogInspection
        );
    }
}
