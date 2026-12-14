// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Linear 连接器的设置：一个团队，用个人 API Key 通过 GraphQL API 建 issue。

use std::collections::BTreeMap;

use kernel::{Error, Result};
use serde::{Deserialize, Serialize};

use super::{mapped, names};

/// Linear 的 GraphQL API。
pub const LINEAR_API_URL: &str = "https://api.linear.app/graphql";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinearSettings {
    /// 团队的标识，如 `OPS`（issue 编号的前缀）。
    pub team_key: String,
    /// 每张单都加的标签名；团队或工作区里没有的跳过。
    #[serde(default)]
    pub labels: Vec<String>,
    /// 严重度或优先级 → Linear 的优先级：1 紧急、2 高、3 中、4 低；没写的不设。
    #[serde(default)]
    pub priorities: BTreeMap<String, String>,
    /// 解决事件时移到的状态名；空着用团队里排在最前的「已完成」类状态。
    #[serde(default)]
    pub resolve_state: String,
}

impl LinearSettings {
    pub(super) fn validate(&mut self) -> Result<()> {
        self.team_key = self.team_key.trim().to_string();
        self.resolve_state = self.resolve_state.trim().to_string();

        let team_key = !self.team_key.is_empty()
            && self.team_key.chars().count() <= 20
            && self.team_key.chars().all(|c| c.is_ascii_alphanumeric());

        if !team_key {
            return Err(Error::invalid(
                "Linear needs the team's key, like OPS: letters and digits",
            ));
        }

        self.labels = names(std::mem::take(&mut self.labels), "label", 20, 80)?;
        self.priorities = mapped(std::mem::take(&mut self.priorities));

        if let Some((key, value)) = self
            .priorities
            .iter()
            .find(|(_, value)| linear_priority(value).is_none())
        {
            return Err(Error::invalid(format!(
                "the Linear priority of `{key}` is 1 (urgent) to 4 (low): `{value}` is not"
            )));
        }

        Ok(())
    }
}

/// 映射里写的 Linear 优先级：1 到 4。
pub fn linear_priority(mapped: &str) -> Option<i64> {
    mapped
        .trim()
        .parse::<i64>()
        .ok()
        .filter(|priority| (1..=4).contains(priority))
}
