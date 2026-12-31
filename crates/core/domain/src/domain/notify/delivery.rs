// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

use kernel::{Error, Result, ids::Id, time::TimestampMicros};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStage {
    UserPrimary,
    UserFallback,
    TeamFallback,
    OrganizationFallback,
    Escalation,
    Test,
    /// 不经通知策略、直接发给一个连接器上的固定目标：定时巡检等功能自己选定了渠道。
    Direct,
}

impl DeliveryStage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UserPrimary => "user_primary",
            Self::UserFallback => "user_fallback",
            Self::TeamFallback => "team_fallback",
            Self::OrganizationFallback => "organization_fallback",
            Self::Escalation => "escalation",
            Self::Test => "test",
            Self::Direct => "direct",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "user_primary" => Ok(Self::UserPrimary),
            "user_fallback" => Ok(Self::UserFallback),
            "team_fallback" => Ok(Self::TeamFallback),
            "organization_fallback" => Ok(Self::OrganizationFallback),
            "escalation" => Ok(Self::Escalation),
            "test" => Ok(Self::Test),
            "direct" => Ok(Self::Direct),
            other => Err(Error::internal(format!(
                "unknown notify delivery stage: {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStatus {
    Pending,
    Sending,
    Success,
    Failed,
    Skipped,
    Acknowledged,
    /// 排在电话线路上：这个号码刚拨过，等窗口结束与其间的通知合并成一通电话。
    Queued,
}

impl DeliveryStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Sending => "sending",
            Self::Success => "success",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
            Self::Acknowledged => "acknowledged",
            Self::Queued => "queued",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "pending" => Ok(Self::Pending),
            "sending" => Ok(Self::Sending),
            "success" => Ok(Self::Success),
            "failed" => Ok(Self::Failed),
            "skipped" => Ok(Self::Skipped),
            "acknowledged" => Ok(Self::Acknowledged),
            "queued" => Ok(Self::Queued),
            other => Err(Error::internal(format!(
                "unknown notify delivery status: {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotifyDelivery {
    pub id: Id,
    pub organization_id: Id,
    pub event_id: String,
    pub policy_id: Option<Id>,
    pub recipient_user_id: Option<Id>,
    pub connector_id: Option<Id>,
    pub endpoint_id: Option<Id>,
    pub target_type: String,
    pub target_value_masked: Option<String>,
    pub stage: DeliveryStage,
    pub attempt: i32,
    pub status: DeliveryStatus,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    /// How long the send took, in microseconds.
    pub latency: Option<i64>,
    pub sent_at: Option<TimestampMicros>,
    pub delivered_at: Option<TimestampMicros>,
    pub acknowledged_at: Option<TimestampMicros>,
    pub escalated_at: Option<TimestampMicros>,
    pub idempotency_key: String,
    pub created_at: TimestampMicros,
}

/// 送到一个成员手上的一次告警通知（触发或升级）：同一个通知经几种方式送到只算一次。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageRecord {
    pub user_id: Id,
    pub event_id: String,
    pub at: TimestampMicros,
}

#[derive(Debug, Clone)]
pub struct DeliveryClaim {
    pub delivery: NotifyDelivery,
    pub acquired: bool,
}

#[derive(Debug, Clone)]
pub struct DeliveryCompletion {
    pub status: DeliveryStatus,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    /// How long the send took, in microseconds.
    pub latency: Option<i64>,
    pub delivered_at: Option<TimestampMicros>,
}

#[derive(Debug, Clone, Default)]
pub struct DeliveryFilter {
    pub event_id: Option<String>,
    pub policy_id: Option<Id>,
    pub recipient_user_id: Option<Id>,
    pub connector_id: Option<Id>,
    pub status: Option<DeliveryStatus>,
    pub stage: Option<DeliveryStage>,
    pub from: Option<TimestampMicros>,
    pub to: Option<TimestampMicros>,
    pub limit: u32,
}
