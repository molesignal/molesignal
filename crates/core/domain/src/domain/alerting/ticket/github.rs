// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! GitHub Issues 连接器的设置：一个仓库，用访问令牌（细粒度令牌给这个仓库 Issues 的读写）建 issue。
//! github.com 用默认的 API 地址，GitHub Enterprise Server 写 `https://<主机>/api/v3`。

use std::collections::BTreeMap;

use kernel::{Error, Result};
use serde::{Deserialize, Serialize};

use super::{mapped, names, site};

/// github.com 的 REST API。
pub const GITHUB_API_URL: &str = "https://api.github.com";

fn github_api_url() -> String {
    GITHUB_API_URL.into()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitHubSettings {
    #[serde(default = "github_api_url")]
    pub api_url: String,
    /// 仓库的所有者（用户或组织）。
    pub owner: String,
    pub repo: String,
    /// 每张单都加的标签；仓库里没有的 GitHub 会建出来。
    #[serde(default)]
    pub labels: Vec<String>,
    /// 严重度或优先级 → 标签名；没写的不加。
    #[serde(default)]
    pub priorities: BTreeMap<String, String>,
    /// 建单时指派的人（登录名）。
    #[serde(default)]
    pub assignees: Vec<String>,
}

/// 仓库所有者与仓库名只有字母、数字和 `-_.`。
fn repository_part(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

impl GitHubSettings {
    pub(super) fn validate(&mut self) -> Result<()> {
        self.api_url = site(if self.api_url.trim().is_empty() {
            GITHUB_API_URL
        } else {
            &self.api_url
        })?;
        self.owner = self.owner.trim().to_string();
        self.repo = self.repo.trim().to_string();

        if !repository_part(&self.owner) || !repository_part(&self.repo) {
            return Err(Error::invalid(
                "GitHub needs the repository's owner and name, made of letters, digits and -_.",
            ));
        }

        self.labels = names(std::mem::take(&mut self.labels), "label", 20, 50)?;
        self.assignees = names(std::mem::take(&mut self.assignees), "assignee", 10, 39)?;
        self.priorities = mapped(std::mem::take(&mut self.priorities));

        if let Some((key, label)) = self
            .priorities
            .iter()
            .find(|(_, label)| label.chars().count() > 50)
        {
            return Err(Error::invalid(format!(
                "the GitHub label for `{key}` has at most 50 characters: `{label}` is longer"
            )));
        }

        Ok(())
    }

    /// 仓库在 API 里的路径：`/repos/{owner}/{repo}`。
    pub fn repository_path(&self) -> String {
        format!("/repos/{}/{}", self.owner, self.repo)
    }
}
