// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! 升级策略：PagerDuty 风格的多级派发。
//!
//! 一个 [`EscalationPolicy`] 由若干 [`EscalationStep`] 组成。
//! 每一步只指定接收人和 ack 超时；实际连接器、用户偏好与兜底由 Notify
//! Policy 统一解析。Incident 触发后从 step 0 开始，超时未 ack 则前进。

use kernel::{Error, Result, ids::Id};
use serde::{Deserialize, Serialize};

use super::{incident::Severity, urgency::UrgencyRule};

/// 规则不指定升级策略时的取值。它不是真实的策略 id，而是别名：解析时落到所在组织里
/// 名为 `default` 的策略，见 [`EscalationPolicy::resolve`]。
pub const DEFAULT_POLICY_ID: &str = "default";

/// 「确认后仍未解决」最短多久：5 分钟，微秒。
pub const MIN_ACK_RETRIGGER_TIME: i64 = 5 * 60 * 1_000_000;

/// 「确认后仍未解决」最长多久：24 小时，微秒。
pub const MAX_ACK_RETRIGGER_TIME: i64 = 24 * 60 * 60 * 1_000_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EscalationPolicy {
    pub id: Id,
    pub org_id: Id,
    pub name: String,
    pub steps: Vec<EscalationStep>,
    /// 走完所有步骤后是否循环；true 时配合 max_loops。
    pub repeat: bool,
    pub max_loops: u32,
    /// 确认后过这么久（微秒）还没解决，事件退回未确认，重新通知负责人；没人确认就继续升级。
    /// 空着时确认后不再提醒。
    #[serde(default)]
    pub ack_retrigger_time: Option<i64>,
    /// 走这条策略、又没有明确指定紧急度的事件怎么定紧急度；默认按严重度。
    #[serde(default)]
    pub urgency_rule: UrgencyRule,
    /// 低紧急度事件也照常往下升级、整轮重复；默认只通知第一级。
    #[serde(default)]
    pub escalate_low_urgency: bool,
}

/// 「确认后仍未解决」的时长要在 5 分钟到 24 小时之间。
pub fn validate_ack_retrigger(micros: Option<i64>) -> Result<()> {
    match micros {
        Some(micros) if !(MIN_ACK_RETRIGGER_TIME..=MAX_ACK_RETRIGGER_TIME).contains(&micros) => {
            Err(Error::invalid(
                "ackRetriggerTime must be between 5 minutes and 24 hours",
            ))
        }
        _ => Ok(()),
    }
}

impl EscalationPolicy {
    /// 在同一组织的策略里找 `reference` 指向的那条：先按 id 精确匹配；`reference` 是
    /// [`DEFAULT_POLICY_ID`] 别名时，再找名为 `default` 的策略（不区分大小写）。
    pub fn resolve<'a>(policies: &'a [Self], reference: &Id) -> Option<&'a Self> {
        policies
            .iter()
            .find(|policy| policy.id == *reference)
            .or_else(|| {
                if reference.0 != DEFAULT_POLICY_ID {
                    return None;
                }

                policies
                    .iter()
                    .find(|policy| policy.name.trim().eq_ignore_ascii_case(DEFAULT_POLICY_ID))
            })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EscalationStep {
    pub targets: Vec<EscalationTarget>,
    /// 本步派发后多久没 ack 就升级，秒。
    pub ack_timeout_secs: u32,
    /// 仅当 incident.severity >= min_severity 时本步才生效（级别路由）。
    /// None = 不过滤。
    #[serde(default)]
    pub min_severity: Option<Severity>,
}

/// 创建或更新策略时提交的升级步骤。`ack_timeout_secs` 可省略，省略时取
/// `[alert].default_ack_timeout_secs`，保存后每一步都带有确定的超时。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EscalationStepInput {
    pub targets: Vec<EscalationTarget>,
    #[serde(default)]
    pub ack_timeout_secs: Option<u32>,
    #[serde(default)]
    pub min_severity: Option<Severity>,
}

impl EscalationStepInput {
    pub fn into_step(self, default_ack_timeout: std::time::Duration) -> EscalationStep {
        let default_ack_timeout_secs =
            u32::try_from(default_ack_timeout.as_secs()).unwrap_or(u32::MAX);

        EscalationStep {
            targets: self.targets,
            ack_timeout_secs: self.ack_timeout_secs.unwrap_or(default_ack_timeout_secs),
            min_severity: self.min_severity,
        }
    }
}

impl EscalationStep {
    /// 给定 incident 严重度，本 step 是否适用（级别路由过滤）。
    pub fn applies_to(&self, severity: Severity) -> bool {
        self.min_severity.is_none_or(|min| severity >= min)
    }
}

/// 派发目标。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum EscalationTarget {
    /// 直接指定到具体用户。
    User { user_id: Id },
    /// 通过排班决定当前值班人。
    Schedule { schedule_id: Id },
    /// 广播到整个团队。
    Team { team_id: Id },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(id: &str, name: &str) -> EscalationPolicy {
        EscalationPolicy {
            id: Id::from_string(id),
            org_id: Id::from_string("org"),
            name: name.to_owned(),
            steps: Vec::new(),
            repeat: false,
            max_loops: 1,
            ack_retrigger_time: None,
            urgency_rule: Default::default(),
            escalate_low_urgency: false,
        }
    }

    #[test]
    fn resolve_prefers_exact_id_then_default_name() {
        let policies = vec![policy("p1", "Primary"), policy("p2", " Default ")];

        let exact = EscalationPolicy::resolve(&policies, &Id::from_string("p1"));
        assert_eq!(exact.map(|p| p.id.0.as_str()), Some("p1"));

        let alias = EscalationPolicy::resolve(&policies, &Id::from_string(DEFAULT_POLICY_ID));
        assert_eq!(alias.map(|p| p.id.0.as_str()), Some("p2"));

        assert!(EscalationPolicy::resolve(&policies, &Id::from_string("missing")).is_none());
    }

    #[test]
    fn default_alias_without_a_default_policy_matches_nothing() {
        let policies = vec![policy("p1", "Primary")];
        assert!(
            EscalationPolicy::resolve(&policies, &Id::from_string(DEFAULT_POLICY_ID)).is_none()
        );
    }

    #[test]
    fn omitted_ack_timeout_takes_the_configured_default() {
        let omitted: EscalationStepInput =
            serde_json::from_str(r#"{"targets":[{"kind":"user","userId":"u1"}]}"#)
                .expect("ack_timeout_secs is optional");
        assert_eq!(
            omitted
                .into_step(std::time::Duration::from_secs(420))
                .ack_timeout_secs,
            420
        );

        let explicit: EscalationStepInput =
            serde_json::from_str(r#"{"targets":[],"ackTimeoutSecs":0,"minSeverity":null}"#)
                .expect("explicit timeout");
        assert_eq!(
            explicit
                .into_step(std::time::Duration::from_secs(420))
                .ack_timeout_secs,
            0,
            "an explicit zero is kept"
        );
    }

    #[test]
    fn the_retrigger_wait_is_bounded() {
        assert!(validate_ack_retrigger(None).is_ok());
        assert!(validate_ack_retrigger(Some(MIN_ACK_RETRIGGER_TIME)).is_ok());
        assert!(validate_ack_retrigger(Some(MAX_ACK_RETRIGGER_TIME)).is_ok());
        assert!(validate_ack_retrigger(Some(60_000_000)).is_err());
        assert!(validate_ack_retrigger(Some(MAX_ACK_RETRIGGER_TIME + 1)).is_err());

        let old: EscalationPolicy = serde_json::from_str(
            r#"{"id":"p","orgId":"o","name":"n","steps":[],"repeat":false,"maxLoops":1}"#,
        )
        .expect("a policy saved before the setting existed");
        assert_eq!(old.ack_retrigger_time, None);
    }

    /// 3 个 target variant 都 round-trip 一致，避免 escalation_policies.steps JSON 写入 ↔ 读出
    /// 时丢失字段。
    #[test]
    fn escalation_target_serde_roundtrip() {
        let targets = vec![
            EscalationTarget::User {
                user_id: Id("u1".into()),
            },
            EscalationTarget::Schedule {
                schedule_id: Id("s1".into()),
            },
            EscalationTarget::Team {
                team_id: Id("t1".into()),
            },
        ];
        for t in &targets {
            let s = serde_json::to_string(t).expect("serialize");
            let parsed: EscalationTarget = serde_json::from_str(&s).expect("deserialize");
            assert_eq!(&parsed, t, "roundtrip mismatch for {s}");
        }
    }
}
