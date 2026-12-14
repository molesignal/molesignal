// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! GitLab Issues：REST API v4，访问令牌放在 `PRIVATE-TOKEN`。描述与评论是 Markdown。只连实例地址解析出
//! 的地址，不跟随跳转。
//!
//! - 可以建成普通 issue 或 incident（`issue_type`）。
//! - 优先级写成标签：映射里是严重度或优先级 → 标签名（如 `priority::1`）。
//! - 状态是 `opened` 或 `closed`；关了就算完结。解决事件时关掉（`state_event=close`）。

use std::time::Duration;

use domain::alerting::ticket::{GitLabSettings, TicketConnector};
use kernel::{Error, Result};
use reqwest::{Method, RequestBuilder, header::USER_AGENT};
use serde_json::{Value, json};

use super::{CreatedTicket, TicketDraft, TicketState, markdown};
use crate::infra::connectors::dispatcher::http::pinned_client;

const TIMEOUT: Duration = Duration::from_secs(20);

/// issue 标题的上限。
const MAX_TITLE_CHARS: usize = 255;

pub struct GitLabClient {
    settings: GitLabSettings,
    token: String,
    client: reqwest::Client,
}

impl GitLabClient {
    pub async fn new(connector: &TicketConnector) -> Result<Self> {
        let settings = connector.gitlab()?;
        let token = connector
            .secret("apiToken")
            .ok_or_else(|| Error::invalid("the GitLab connector has no access token"))?
            .to_string();
        let site = url::Url::parse(&settings.site_url)
            .map_err(|error| Error::invalid(format!("GitLab address: {error}")))?;

        Ok(Self {
            client: pinned_client(&site, TIMEOUT).await?,
            settings,
            token,
        })
    }

    fn request(&self, method: Method, url: String) -> RequestBuilder {
        self.client
            .request(method, url)
            .header(USER_AGENT, "MoleSignal")
            .header("Accept", "application/json")
            .header("PRIVATE-TOKEN", &self.token)
    }

    async fn send(&self, builder: RequestBuilder) -> Result<Value> {
        let response = builder
            .send()
            .await
            .map_err(|error| Error::unavailable(format!("GitLab could not be reached: {error}")))?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();

        if !status.is_success() {
            return Err(Error::unavailable(format!(
                "GitLab answered {status}: {}",
                gitlab_error(&text)
            )));
        }

        Ok(serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    fn issue_url(&self, iid: &str) -> String {
        format!("{}/issues/{}", self.settings.project_path(), iid_of(iid))
    }

    /// 令牌能用、项目看得到并开着 Issues：返回「用户名 · 项目路径」。
    pub async fn check(&self) -> Result<String> {
        let me = self
            .send(self.request(
                Method::GET,
                format!("{}/api/v4/user", self.settings.site_url),
            ))
            .await?;
        let project = self
            .send(self.request(Method::GET, self.settings.project_path()))
            .await?;

        if project["issues_enabled"].as_bool() == Some(false) {
            return Err(Error::invalid(format!(
                "Issues are turned off in {}",
                project["path_with_namespace"].as_str().unwrap_or_default()
            )));
        }

        Ok(format!(
            "{} · {}",
            me["username"].as_str().unwrap_or_default(),
            project["path_with_namespace"].as_str().unwrap_or_default()
        ))
    }

    pub async fn create(&self, draft: &TicketDraft) -> Result<CreatedTicket> {
        let created = self
            .send(
                self.request(
                    Method::POST,
                    format!("{}/issues", self.settings.project_path()),
                )
                .json(&self.issue_body(draft)),
            )
            .await?;

        let iid = created["iid"]
            .as_i64()
            .ok_or_else(|| Error::unavailable("GitLab did not return the issue number"))?;
        let key = created["references"]["full"].as_str().map_or_else(
            || format!("{}#{iid}", self.settings.project),
            str::to_string,
        );

        Ok(CreatedTicket {
            external_id: iid.to_string(),
            external_key: key,
            url: created["web_url"].as_str().unwrap_or_default().to_string(),
        })
    }

    pub async fn state(&self, iid: &str) -> Result<TicketState> {
        let issue = self
            .send(self.request(Method::GET, self.issue_url(iid)))
            .await?;

        Ok(state_of(&issue))
    }

    pub async fn comment(&self, iid: &str, text: &str) -> Result<()> {
        self.send(
            self.request(Method::POST, format!("{}/notes", self.issue_url(iid)))
                .json(&json!({ "body": text })),
        )
        .await?;

        Ok(())
    }

    /// 关掉；已经关了的不再动。返回动没动。
    pub async fn finish(&self, iid: &str) -> Result<bool> {
        if self.state(iid).await?.done {
            return Ok(false);
        }

        self.send(
            self.request(Method::PUT, self.issue_url(iid))
                .json(&json!({ "state_event": "close" })),
        )
        .await?;

        Ok(true)
    }

    fn issue_body(&self, draft: &TicketDraft) -> Value {
        let labels = draft.labels_with(
            &self.settings.labels,
            draft.mapped_priority(&self.settings.priorities),
        );

        json!({
            "title": draft.summary.chars().take(MAX_TITLE_CHARS).collect::<String>(),
            "description": markdown(draft),
            "issue_type": self.settings.issue_type.as_str(),
            "labels": labels.join(","),
        })
    }
}

fn state_of(issue: &Value) -> TicketState {
    let state = issue["state"].as_str().unwrap_or_default();

    TicketState {
        status: state.to_string(),
        done: state == "closed",
    }
}

/// 项目里的 issue 编号只有数字。
fn iid_of(iid: &str) -> String {
    iid.chars().filter(char::is_ascii_digit).collect()
}

/// GitLab 的错误在 `message`（字符串，或字段 → 消息列表）或 `error` 里。
fn gitlab_error(text: &str) -> String {
    let parsed: Value = serde_json::from_str(text).unwrap_or(Value::Null);

    let message = match &parsed["message"] {
        Value::String(message) => message.clone(),
        Value::Object(fields) => fields
            .iter()
            .map(|(field, messages)| {
                let messages = messages
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{field}: {messages}")
            })
            .collect::<Vec<_>>()
            .join("; "),
        _ => parsed["error"].as_str().unwrap_or_default().to_string(),
    };

    if message.is_empty() {
        text.chars().take(300).collect()
    } else {
        message
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closed_issue_is_done() {
        assert!(state_of(&json!({ "state": "closed" })).done);
        assert_eq!(
            state_of(&json!({ "state": "opened" })),
            TicketState {
                status: "opened".into(),
                done: false
            }
        );
    }

    #[test]
    fn gitlab_errors_are_read_from_its_answer() {
        assert_eq!(
            gitlab_error(r#"{"message":"404 Project Not Found"}"#),
            "404 Project Not Found"
        );
        assert_eq!(
            gitlab_error(r#"{"message":{"title":["is too long"]}}"#),
            "title: is too long"
        );
        assert_eq!(
            gitlab_error(r#"{"error":"insufficient_scope"}"#),
            "insufficient_scope"
        );
    }
}
