// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! GitLab Issues 连接器的设置：一个项目，用个人或项目访问令牌（`api` 范围）建 issue 或 incident。
//! gitlab.com 用默认地址，自建的写实例地址。

use std::collections::BTreeMap;

use kernel::{Error, Result};
use serde::{Deserialize, Serialize};

use super::{mapped, names, site};

/// gitlab.com。
pub const GITLAB_SITE_URL: &str = "https://gitlab.com";

fn gitlab_site_url() -> String {
    GITLAB_SITE_URL.into()
}

/// 建成哪种工作项：普通 issue，或 GitLab 的 incident（带事件时间线的那种）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitLabIssueType {
    #[default]
    Issue,
    Incident,
}

impl GitLabIssueType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Issue => "issue",
            Self::Incident => "incident",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitLabSettings {
    #[serde(default = "gitlab_site_url")]
    pub site_url: String,
    /// 项目的完整路径（`group/project`）或数字 ID。
    pub project: String,
    #[serde(default)]
    pub issue_type: GitLabIssueType,
    /// 每张单都加的标签；项目里没有的 GitLab 会建出来。
    #[serde(default)]
    pub labels: Vec<String>,
    /// 严重度或优先级 → 标签名；没写的不加。
    #[serde(default)]
    pub priorities: BTreeMap<String, String>,
}

impl GitLabSettings {
    pub(super) fn validate(&mut self) -> Result<()> {
        self.site_url = site(if self.site_url.trim().is_empty() {
            GITLAB_SITE_URL
        } else {
            &self.site_url
        })?;
        self.project = self.project.trim().trim_matches('/').to_string();

        let project_path = !self.project.is_empty()
            && self
                .project
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'));

        if !project_path {
            return Err(Error::invalid(
                "GitLab needs the project's full path, like group/project, or its ID",
            ));
        }

        self.labels = names(std::mem::take(&mut self.labels), "label", 20, 255)?;
        self.priorities = mapped(std::mem::take(&mut self.priorities));

        // 标签在 API 里用逗号隔开。
        let comma = self
            .labels
            .iter()
            .chain(self.priorities.values())
            .find(|label| label.contains(','));

        if let Some(label) = comma {
            return Err(Error::invalid(format!(
                "a GitLab label has no comma: `{label}`"
            )));
        }

        Ok(())
    }

    /// 项目在 API 里的路径：`/api/v4/projects/{路径编码后的项目}`。
    pub fn project_path(&self) -> String {
        format!(
            "{}/api/v4/projects/{}",
            self.site_url,
            self.project.replace('/', "%2F")
        )
    }
}
