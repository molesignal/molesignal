// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! 飞书项目（Meegle）连接器的设置。

use std::collections::BTreeMap;

use kernel::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 飞书项目的平台：国内是飞书项目，海外是 Meegle。地址随平台定，不能改。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeegleSite {
    #[default]
    Feishu,
    Lark,
}

/// 各平台的地址，第一个是默认的。
pub const MEEGLE_SITES: [(MeegleSite, &str); 2] = [
    (MeegleSite::Feishu, "https://project.feishu.cn"),
    (MeegleSite::Lark, "https://meegle.com"),
];

impl MeegleSite {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Feishu => "feishu",
            Self::Lark => "lark",
        }
    }

    pub fn base_url(self) -> &'static str {
        MEEGLE_SITES
            .iter()
            .find(|(site, _)| *site == self)
            .map_or(MEEGLE_SITES[0].1, |(_, url)| url)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeegleSettings {
    /// 平台：飞书项目或 Meegle，地址随它定。
    #[serde(default)]
    pub site: MeegleSite,
    pub plugin_id: String,
    /// 以谁的身份（user_key）。
    pub user_key: String,
    /// 空间（project_key）。
    pub project_key: String,
    pub work_item_type_key: String,
    /// 优先级字段的 key；空着不设优先级。
    #[serde(default)]
    pub priority_field: String,
    /// 严重度 → 优先级选项的值。
    #[serde(default)]
    pub priorities: BTreeMap<String, String>,
    /// 建单时其他字段的默认值（field_key → 值）。
    #[serde(default)]
    pub fields: serde_json::Map<String, Value>,
    /// 状态流：解决事件时走的流转 ID。
    #[serde(default)]
    pub resolve_transition_id: Option<i64>,
    /// 节点流：解决事件时完成的节点 ID。
    #[serde(default)]
    pub resolve_node_id: String,
    /// 算完结的状态 key。
    #[serde(default)]
    pub done_states: Vec<String>,
}

impl MeegleSettings {
    pub(super) fn validate(&self) -> Result<()> {
        let named = [
            &self.plugin_id,
            &self.user_key,
            &self.project_key,
            &self.work_item_type_key,
        ];

        if named.iter().any(|value| value.trim().is_empty()) {
            return Err(Error::invalid(
                "Meegle needs the plugin ID, user key, project key and work item type",
            ));
        }

        Ok(())
    }
}
