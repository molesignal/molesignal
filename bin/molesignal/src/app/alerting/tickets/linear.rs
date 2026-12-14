// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Linear：GraphQL API，个人 API Key 原样放在 `Authorization`。描述与评论是 Markdown。只连
//! `api.linear.app`，不跟随跳转。
//!
//! - 团队按标识（如 `OPS`）找；标签按名字找，团队与工作区里都没有的跳过。
//! - 优先级直接写：映射里是严重度或优先级 → 1 紧急、2 高、3 中、4 低。
//! - 状态类型是 `completed` 或 `canceled` 就算完结。解决事件时移到连接器上写的状态，没写就移到
//!   团队里排在最前的 `completed` 类状态。

use std::time::Duration;

use domain::alerting::ticket::{LINEAR_API_URL, LinearSettings, TicketConnector, linear_priority};
use kernel::{Error, Result};
use reqwest::header::USER_AGENT;
use serde_json::{Value, json};

use super::{CreatedTicket, TicketDraft, TicketState, markdown};
use crate::infra::connectors::dispatcher::http::pinned_client;

const TIMEOUT: Duration = Duration::from_secs(20);

/// issue 标题的上限。
const MAX_TITLE_CHARS: usize = 255;

pub struct LinearClient {
    settings: LinearSettings,
    api_key: String,
    client: reqwest::Client,
}

impl LinearClient {
    pub async fn new(connector: &TicketConnector) -> Result<Self> {
        let settings = connector.linear()?;
        let api_key = connector
            .secret("apiKey")
            .ok_or_else(|| Error::invalid("the Linear connector has no API key"))?
            .to_string();
        let api = url::Url::parse(LINEAR_API_URL)
            .map_err(|error| Error::internal(format!("Linear API address: {error}")))?;

        Ok(Self {
            client: pinned_client(&api, TIMEOUT).await?,
            settings,
            api_key,
        })
    }

    /// 一次 GraphQL 请求，返回 `data`；`errors` 里有东西就算失败。
    async fn graphql(&self, query: &str, variables: Value) -> Result<Value> {
        let response = self
            .client
            .post(LINEAR_API_URL)
            .header(USER_AGENT, "MoleSignal")
            .header("Authorization", &self.api_key)
            .json(&json!({ "query": query, "variables": variables }))
            .send()
            .await
            .map_err(|error| Error::unavailable(format!("Linear could not be reached: {error}")))?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);

        if let Some(message) = graphql_error(&parsed) {
            return Err(Error::unavailable(format!(
                "Linear answered {status}: {message}"
            )));
        }

        if !status.is_success() {
            return Err(Error::unavailable(format!(
                "Linear answered {status}: {}",
                text.chars().take(300).collect::<String>()
            )));
        }

        Ok(parsed["data"].clone())
    }

    fn first_team(&self, data: &Value) -> Result<String> {
        data["teams"]["nodes"][0]["id"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| {
                Error::invalid(format!(
                    "Linear has no team with the key {}",
                    self.settings.team_key
                ))
            })
    }

    /// API Key 能用、团队找得到：返回「名字 · 团队」。
    pub async fn check(&self) -> Result<String> {
        let data = self
            .graphql(
                "query($key: String!) { viewer { name } \
                 teams(filter: { key: { eq: $key } }) { nodes { id name } } }",
                json!({ "key": self.settings.team_key }),
            )
            .await?;

        self.first_team(&data)?;

        Ok(format!(
            "{} · {}",
            data["viewer"]["name"].as_str().unwrap_or_default(),
            data["teams"]["nodes"][0]["name"]
                .as_str()
                .unwrap_or_default()
        ))
    }

    pub async fn create(&self, draft: &TicketDraft) -> Result<CreatedTicket> {
        let wanted = draft.labels_with(&self.settings.labels, None);
        let data = self
            .graphql(
                "query($key: String!, $labels: [String!]) { \
                 teams(filter: { key: { eq: $key } }) { nodes { id } } \
                 issueLabels(filter: { name: { in: $labels } }) { nodes { id team { id } } } }",
                json!({ "key": self.settings.team_key, "labels": wanted }),
            )
            .await?;

        let team_id = self.first_team(&data)?;
        let label_ids = usable_labels(&data, &team_id);

        let mut input = json!({
            "teamId": team_id,
            "title": draft.summary.chars().take(MAX_TITLE_CHARS).collect::<String>(),
            "description": markdown(draft),
            "labelIds": label_ids,
        });

        if let Some(priority) = draft
            .mapped_priority(&self.settings.priorities)
            .and_then(|mapped| linear_priority(mapped))
        {
            input["priority"] = json!(priority);
        }

        let created = self
            .graphql(
                "mutation($input: IssueCreateInput!) { issueCreate(input: $input) { \
                 success issue { id identifier url } } }",
                json!({ "input": input }),
            )
            .await?;
        let issue = &created["issueCreate"]["issue"];

        let id = issue["id"]
            .as_str()
            .ok_or_else(|| Error::unavailable("Linear did not return the issue"))?;

        Ok(CreatedTicket {
            external_id: id.to_string(),
            external_key: issue["identifier"].as_str().unwrap_or(id).to_string(),
            url: issue["url"].as_str().unwrap_or_default().to_string(),
        })
    }

    pub async fn state(&self, id: &str) -> Result<TicketState> {
        let data = self
            .graphql(
                "query($id: String!) { issue(id: $id) { state { name type } } }",
                json!({ "id": id }),
            )
            .await?;

        Ok(state_of(&data["issue"]["state"]))
    }

    pub async fn comment(&self, id: &str, text: &str) -> Result<()> {
        self.graphql(
            "mutation($input: CommentCreateInput!) { commentCreate(input: $input) { success } }",
            json!({ "input": { "issueId": id, "body": text } }),
        )
        .await?;

        Ok(())
    }

    /// 移到完结的状态；已经完结、或团队里找不到这样的状态时不动。返回动没动。
    pub async fn finish(&self, id: &str) -> Result<bool> {
        let data = self
            .graphql(
                "query($id: String!) { issue(id: $id) { state { name type } \
                 team { states { nodes { id name type position } } } } }",
                json!({ "id": id }),
            )
            .await?;
        let issue = &data["issue"];

        if state_of(&issue["state"]).done {
            return Ok(false);
        }

        let Some(state_id) = pick_state(
            &issue["team"]["states"]["nodes"],
            &self.settings.resolve_state,
        ) else {
            return Ok(false);
        };

        self.graphql(
            "mutation($id: String!, $input: IssueUpdateInput!) { \
             issueUpdate(id: $id, input: $input) { success } }",
            json!({ "id": id, "input": { "stateId": state_id } }),
        )
        .await?;

        Ok(true)
    }
}

fn state_of(state: &Value) -> TicketState {
    let kind = state["type"].as_str().unwrap_or_default();

    TicketState {
        status: state["name"].as_str().unwrap_or(kind).to_string(),
        done: matches!(kind, "completed" | "canceled"),
    }
}

/// 找到的标签里属于这个团队或整个工作区的。
fn usable_labels(data: &Value, team_id: &str) -> Vec<String> {
    data["issueLabels"]["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|label| label["team"].is_null() || label["team"]["id"].as_str() == Some(team_id))
        .filter_map(|label| label["id"].as_str().map(str::to_string))
        .collect()
}

/// 解决时移到的状态：写了名字就按名字（不分大小写），没写就是排在最前的 `completed` 类状态。
fn pick_state(states: &Value, wanted: &str) -> Option<String> {
    let states = states.as_array()?;

    let chosen = if wanted.is_empty() {
        states
            .iter()
            .filter(|state| state["type"].as_str() == Some("completed"))
            .min_by(|a, b| {
                let position = |state: &Value| state["position"].as_f64().unwrap_or(f64::MAX);
                position(a).total_cmp(&position(b))
            })
    } else {
        states.iter().find(|state| {
            state["name"]
                .as_str()
                .is_some_and(|name| name.eq_ignore_ascii_case(wanted))
        })
    }?;

    chosen["id"].as_str().map(str::to_string)
}

fn graphql_error(parsed: &Value) -> Option<String> {
    let messages = parsed["errors"]
        .as_array()?
        .iter()
        .filter_map(|error| {
            error["extensions"]["userPresentableMessage"]
                .as_str()
                .or_else(|| error["message"].as_str())
        })
        .collect::<Vec<_>>();

    (!messages.is_empty()).then(|| messages.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_and_canceled_states_are_done() {
        assert!(state_of(&json!({ "name": "Done", "type": "completed" })).done);
        assert!(state_of(&json!({ "name": "Duplicate", "type": "canceled" })).done);
        assert_eq!(
            state_of(&json!({ "name": "In Progress", "type": "started" })),
            TicketState {
                status: "In Progress".into(),
                done: false
            }
        );
    }

    #[test]
    fn the_resolve_state_is_the_named_one_or_the_first_completed() {
        let states = json!([
            { "id": "s1", "name": "Todo", "type": "unstarted", "position": 1.0 },
            { "id": "s3", "name": "Released", "type": "completed", "position": 5.0 },
            { "id": "s2", "name": "Done", "type": "completed", "position": 3.0 }
        ]);

        assert_eq!(pick_state(&states, ""), Some("s2".into()));
        assert_eq!(pick_state(&states, "released"), Some("s3".into()));
        assert_eq!(pick_state(&states, "Shipped"), None);
    }

    #[test]
    fn labels_of_other_teams_are_skipped() {
        let data = json!({ "issueLabels": { "nodes": [
            { "id": "l1", "team": null },
            { "id": "l2", "team": { "id": "t1" } },
            { "id": "l3", "team": { "id": "t2" } }
        ]}});

        assert_eq!(usable_labels(&data, "t1"), vec!["l1", "l2"]);
    }

    #[test]
    fn graphql_errors_prefer_the_message_for_people() {
        let parsed = json!({ "errors": [
            { "message": "Argument Validation Error", "extensions": { "userPresentableMessage": "Title is required" } },
            { "message": "Entity not found" }
        ]});

        assert_eq!(
            graphql_error(&parsed),
            Some("Title is required; Entity not found".into())
        );
        assert_eq!(graphql_error(&json!({ "data": {} })), None);
    }
}
