// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Jira 连接器的设置。

use std::collections::BTreeMap;

use kernel::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::site;

/// Jira 部署方式：Cloud 用邮箱 + API Token 和 REST v3；Data Center 用个人访问令牌和 REST v2。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JiraDeployment {
    #[default]
    Cloud,
    DataCenter,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JiraSettings {
    pub site_url: String,
    #[serde(default)]
    pub deployment: JiraDeployment,
    /// Cloud 的账号邮箱。
    #[serde(default)]
    pub email: String,
    pub project_key: String,
    pub issue_type: String,
    /// 严重度 → 优先级名字；没写的不设优先级。
    #[serde(default)]
    pub priorities: BTreeMap<String, String>,
    #[serde(default)]
    pub labels: Vec<String>,
    /// 建单时其他字段的默认值（Jira 字段 ID → 值）。
    #[serde(default)]
    pub fields: serde_json::Map<String, Value>,
    /// 解决事件时走的流转（名字或 ID）；空着时找第一个通往完结类状态的流转。
    #[serde(default)]
    pub resolve_transition: String,
}

impl JiraSettings {
    pub(super) fn validate(&mut self) -> Result<()> {
        self.site_url = site(&self.site_url)?;
        self.project_key = self.project_key.trim().to_string();
        self.issue_type = self.issue_type.trim().to_string();

        if self.project_key.is_empty() || self.issue_type.is_empty() {
            return Err(Error::invalid(
                "Jira needs the project key and the issue type",
            ));
        }

        if self.deployment == JiraDeployment::Cloud && self.email.trim().is_empty() {
            return Err(Error::invalid(
                "Jira Cloud signs in with the account's email",
            ));
        }

        Ok(())
    }
}
