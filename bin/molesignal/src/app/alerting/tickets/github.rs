// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! GitHub Issues：REST API（`2022-11-28` 版），访问令牌放在 `Authorization: Bearer`。描述与评论是
//! Markdown。只连 API 地址解析出的地址，不跟随跳转。
//!
//! - 优先级写成标签：映射里是严重度或优先级 → 标签名。
//! - 状态是 `open` 或关闭的原因（`completed`、`not_planned`）；关了就算完结。
//! - 解决事件时以 `completed` 关掉。

use std::time::Duration;

use domain::alerting::ticket::{GitHubSettings, TicketConnector};
use kernel::{Error, Result};
use reqwest::{Method, RequestBuilder, header::USER_AGENT};
use serde_json::{Value, json};

use super::{CreatedTicket, TicketDraft, TicketState, markdown};
use crate::infra::connectors::dispatcher::http::pinned_client;

const TIMEOUT: Duration = Duration::from_secs(20);

/// issue 标题的上限。
const MAX_TITLE_CHARS: usize = 256;

pub struct GitHubClient {
    settings: GitHubSettings,
    token: String,
    client: reqwest::Client,
}

impl GitHubClient {
    pub async fn new(connector: &TicketConnector) -> Result<Self> {
        let settings = connector.github()?;
        let token = connector
            .secret("apiToken")
            .ok_or_else(|| Error::invalid("the GitHub connector has no access token"))?
            .to_string();
        let api = url::Url::parse(&settings.api_url)
            .map_err(|error| Error::invalid(format!("GitHub API address: {error}")))?;

        Ok(Self {
            client: pinned_client(&api, TIMEOUT).await?,
            settings,
            token,
        })
    }

    fn request(&self, method: Method, path: &str) -> RequestBuilder {
        self.client
            .request(method, format!("{}{path}", self.settings.api_url))
            .header(USER_AGENT, "MoleSignal")
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .bearer_auth(&self.token)
    }

    async fn send(&self, builder: RequestBuilder) -> Result<Value> {
        let response = builder
            .send()
            .await
            .map_err(|error| Error::unavailable(format!("GitHub could not be reached: {error}")))?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();

        if !status.is_success() {
            return Err(Error::unavailable(format!(
                "GitHub answered {status}: {}",
                github_error(&text)
            )));
        }

        Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    fn issue_path(&self, number: &str) -> String {
        format!(
            "{}/issues/{}",
            self.settings.repository_path(),
            number_of(number)
        )
    }

    /// 令牌能用、仓库看得到并开着 Issues：返回「登录名 · 仓库」。
    pub async fn check(&self) -> Result<String> {
        let me = self.send(self.request(Method::GET, "/user")).await?;
        let repository = self
            .send(self.request(Method::GET, &self.settings.repository_path()))
            .await?;

        if repository["has_issues"].as_bool() == Some(false) {
            return Err(Error::invalid(format!(
                "Issues are turned off in {}",
                repository["full_name"].as_str().unwrap_or_default()
            )));
        }

        Ok(format!(
            "{} · {}",
            me["login"].as_str().unwrap_or_default(),
            repository["full_name"].as_str().unwrap_or_default()
        ))
    }

    pub async fn create(&self, draft: &TicketDraft) -> Result<CreatedTicket> {
        let created = self
            .send(
                self.request(
                    Method::POST,
                    &format!("{}/issues", self.settings.repository_path()),
                )
                .json(&self.issue_body(draft)),
            )
            .await?;

        let number = created["number"]
            .as_i64()
            .ok_or_else(|| Error::unavailable("GitHub did not return the issue number"))?;

        Ok(CreatedTicket {
            external_id: number.to_string(),
            external_key: format!("{}/{}#{number}", self.settings.owner, self.settings.repo),
            url: created["html_url"].as_str().unwrap_or_default().to_string(),
        })
    }

    pub async fn state(&self, number: &str) -> Result<TicketState> {
        let issue = self
            .send(self.request(Method::GET, &self.issue_path(number)))
            .await?;

        Ok(state_of(&issue))
    }

    pub async fn comment(&self, number: &str, text: &str) -> Result<()> {
        self.send(
            self.request(
                Method::POST,
                &format!("{}/comments", self.issue_path(number)),
            )
            .json(&json!({ "body": text })),
        )
        .await?;

        Ok(())
    }

    /// 以 `completed` 关掉；已经关了的不再动。返回动没动。
    pub async fn finish(&self, number: &str) -> Result<bool> {
        if self.state(number).await?.done {
            return Ok(false);
        }

        self.send(
            self.request(Method::PATCH, &self.issue_path(number))
                .json(&json!({ "state": "closed", "state_reason": "completed" })),
        )
        .await?;

        Ok(true)
    }

    fn issue_body(&self, draft: &TicketDraft) -> Value {
        let labels = draft.labels_with(
            &self.settings.labels,
            draft.mapped_priority(&self.settings.priorities),
        );

        let mut body = json!({
            "title": draft.summary.chars().take(MAX_TITLE_CHARS).collect::<String>(),
            "body": markdown(draft),
            "labels": labels,
        });

        if !self.settings.assignees.is_empty() {
            body["assignees"] = json!(self.settings.assignees);
        }

        body
    }
}

fn state_of(issue: &Value) -> TicketState {
    let closed = issue["state"].as_str() == Some("closed");
    let status = if closed {
        issue["state_reason"].as_str().unwrap_or("closed")
    } else {
        "open"
    };

    TicketState {
        status: status.to_string(),
        done: closed,
    }
}

/// issue 编号只有数字。
fn number_of(number: &str) -> String {
    number.chars().filter(char::is_ascii_digit).collect()
}

fn github_error(text: &str) -> String {
    let parsed: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    let message = parsed["message"].as_str().unwrap_or_default();

    let details = parsed["errors"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|error| {
            error["message"].as_str().map(str::to_string).or_else(|| {
                let field = error["field"].as_str()?;
                Some(format!(
                    "{field}: {}",
                    error["code"].as_str().unwrap_or_default()
                ))
            })
        })
        .collect::<Vec<_>>();

    match (message.is_empty(), details.is_empty()) {
        (true, _) => text.chars().take(300).collect(),
        (false, true) => message.to_string(),
        (false, false) => format!("{message} ({})", details.join("; ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closed_issue_is_done_and_says_why() {
        let open = state_of(&json!({ "state": "open", "state_reason": null }));
        assert_eq!(
            open,
            TicketState {
                status: "open".into(),
                done: false
            }
        );

        let completed = state_of(&json!({ "state": "closed", "state_reason": "completed" }));
        assert_eq!(
            completed,
            TicketState {
                status: "completed".into(),
                done: true
            }
        );

        let closed = state_of(&json!({ "state": "closed" }));
        assert_eq!(closed.status, "closed");
    }

    #[test]
    fn github_errors_are_read_from_its_answer() {
        assert_eq!(
            github_error(
                r#"{"message":"Validation Failed","errors":[{"resource":"Issue","field":"assignees","code":"invalid"}]}"#
            ),
            "Validation Failed (assignees: invalid)"
        );
        assert_eq!(github_error(r#"{"message":"Not Found"}"#), "Not Found");
        assert_eq!(github_error("gateway down"), "gateway down");
    }

    #[test]
    fn issue_numbers_keep_only_digits() {
        assert_eq!(number_of("42"), "42");
        assert_eq!(number_of("../42?x"), "42");
    }
}
