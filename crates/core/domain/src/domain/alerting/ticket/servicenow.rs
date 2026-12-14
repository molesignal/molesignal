// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! ServiceNow 连接器的设置。

use std::collections::BTreeMap;

use kernel::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::site;

/// ServiceNow 怎么认证。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceNowAuth {
    /// 用户名和密码（秘密 `password`）。
    #[default]
    Basic,
    /// OAuth 客户端凭证（秘密 `client_secret`）。
    Oauth,
    /// API Key（秘密 `api_key`）。
    ApiKey,
}

fn servicenow_table() -> String {
    "incident".into()
}

fn servicenow_resolve_state() -> String {
    "6".into()
}

fn servicenow_close_code() -> String {
    "Solution provided".into()
}

fn servicenow_done_states() -> Vec<String> {
    ["6", "7", "8"].map(str::to_string).to_vec()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceNowSettings {
    /// 实例地址，如 `https://acme.service-now.com`。
    pub instance_url: String,
    #[serde(default)]
    pub auth: ServiceNowAuth,
    /// 基本认证的用户名。
    #[serde(default)]
    pub username: String,
    /// OAuth 的客户端 ID。
    #[serde(default)]
    pub client_id: String,
    /// 建单的表；要继承 `task`。
    #[serde(default = "servicenow_table")]
    pub table: String,
    /// 分派组（`sys_id`）。
    #[serde(default)]
    pub assignment_group: String,
    /// 提单人（`sys_id`）。
    #[serde(default)]
    pub caller_id: String,
    #[serde(default)]
    pub category: String,
    /// 严重度或优先级 → `impact/urgency`，只写一个数字时两个都用它；没写的不设。
    #[serde(default)]
    pub priorities: BTreeMap<String, String>,
    /// 建单时其他字段的默认值（字段名 → 值）。
    #[serde(default)]
    pub fields: serde_json::Map<String, Value>,
    /// 解决事件时写的 `state` 的值。
    #[serde(default = "servicenow_resolve_state")]
    pub resolve_state: String,
    /// 解决事件时写的 `close_code`；空着不写。各实例的选项不一样。
    #[serde(default = "servicenow_close_code")]
    pub close_code: String,
    /// 算完结的 `state` 的值。
    #[serde(default = "servicenow_done_states")]
    pub done_states: Vec<String>,
}

/// 优先级映射里写的 `impact/urgency`，或一个数字两边都用。ServiceNow 的这两个字段是数字。
pub fn servicenow_impact_and_urgency(mapped: &str) -> Option<(String, String)> {
    let mapped = mapped.trim();

    let (impact, urgency) = match mapped.split_once('/') {
        Some((impact, urgency)) => (impact.trim(), urgency.trim()),
        None => (mapped, mapped),
    };

    let number = |value: &str| !value.is_empty() && value.chars().all(|c| c.is_ascii_digit());

    (number(impact) && number(urgency)).then(|| (impact.to_string(), urgency.to_string()))
}

impl ServiceNowSettings {
    pub(super) fn validate(&mut self) -> Result<()> {
        self.instance_url = site(&self.instance_url)?;
        self.table = self.table.trim().to_string();
        self.resolve_state = self.resolve_state.trim().to_string();

        let table_name = !self.table.is_empty()
            && self
                .table
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');

        if !table_name {
            return Err(Error::invalid(
                "the ServiceNow table is a name like `incident`",
            ));
        }

        match self.auth {
            ServiceNowAuth::Basic if self.username.trim().is_empty() => {
                return Err(Error::invalid("basic authentication needs the user name"));
            }
            ServiceNowAuth::Oauth if self.client_id.trim().is_empty() => {
                return Err(Error::invalid("OAuth needs the client ID"));
            }
            _ => {}
        }

        self.priorities
            .retain(|_, mapped| !mapped.trim().is_empty());

        // 写错了不会报错，只是建单时没有优先级：保存时就说。
        if let Some((key, mapped)) = self
            .priorities
            .iter()
            .find(|(_, mapped)| servicenow_impact_and_urgency(mapped).is_none())
        {
            return Err(Error::invalid(format!(
                "the ServiceNow priority of `{key}` is impact/urgency like 2/1, or one number: \
                 `{mapped}` is neither"
            )));
        }

        if self.resolve_state.is_empty() {
            self.resolve_state = servicenow_resolve_state();
        }

        self.done_states = std::mem::take(&mut self.done_states)
            .into_iter()
            .map(|state| state.trim().to_string())
            .filter(|state| !state.is_empty())
            .collect();

        if self.done_states.is_empty() {
            self.done_states = servicenow_done_states();
        }

        Ok(())
    }

    /// 这种认证方式要的秘密。
    pub const fn required_secret(&self) -> &'static str {
        match self.auth {
            ServiceNowAuth::Basic => "password",
            ServiceNowAuth::Oauth => "clientSecret",
            ServiceNowAuth::ApiKey => "apiKey",
        }
    }
}
