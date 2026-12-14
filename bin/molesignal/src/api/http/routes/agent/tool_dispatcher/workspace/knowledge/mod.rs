// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! `list_knowledge`, `read_knowledge`, `search_knowledge` and `edit_knowledge` ([`edit`]).

use agent::{
    knowledge::{
        ENTRY_FILE, health, normalize_path,
        reading::{MAX_READ_LINES, line_window},
    },
    scope::{ChatScope, Scope},
};
use kernel::{Error, Result, time::TimestampMicros};
use serde::Deserialize;
use serde_json::{Value, json};
use tool_runtime::{ToolResult, catalog::BuiltinToolKind};

use super::{WorkspaceCall, parse};

mod edit;

/// Search returns this many sections unless asked for another number, and at most the second.
const SEARCH_DEFAULT: usize = 20;
const SEARCH_MAX: usize = 50;

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Args {
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    team: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    offset: Option<usize>,
}

pub(super) async fn execute(
    call: &WorkspaceCall<'_>,
    kind: BuiltinToolKind,
    arguments: Value,
) -> Result<ToolResult> {
    if kind == BuiltinToolKind::EditKnowledge {
        return edit::edit(call, parse(arguments)?).await;
    }

    let args: Args = parse(arguments)?;

    if kind == BuiltinToolKind::SearchKnowledge && args.scope.is_none() && args.team.is_none() {
        return search(call, loaded(call), &args).await;
    }

    let scope = match requested(call, &args) {
        Ok(scope) => scope,
        Err(error) => return Ok(ToolResult::error(error.to_string())),
    };

    if let Err(refusal) = admit(call, &scope, kind != BuiltinToolKind::SearchKnowledge).await {
        return Ok(refusal);
    }

    match kind {
        BuiltinToolKind::ListKnowledge => list(call, &scope).await,
        BuiltinToolKind::ReadKnowledge => read(call, &scope, &args).await,
        _ => search(call, vec![scope], &args).await,
    }
}

/// The knowledge the arguments name; without one, the team chat's team, else the organization.
fn requested(call: &WorkspaceCall<'_>, args: &Args) -> Result<Scope> {
    let chat_team = call.workspace.scope.team_id().cloned();

    match (args.scope.as_deref(), args.team.as_deref()) {
        (Some("org"), _) => Ok(Scope::Org),
        (Some("team") | None, Some(team)) => Ok(Scope::Team {
            team_id: call.workspace.team(team)?,
        }),
        (Some("team"), None) => chat_team
            .map(|team_id| Scope::Team { team_id })
            .ok_or_else(|| Error::invalid("name the team whose knowledge to read")),
        (None, None) => Ok(chat_team.map_or(Scope::Org, |team_id| Scope::Team { team_id })),
        (Some(other), _) => Err(Error::invalid(format!(
            "knowledge belongs to `org` or a `team`, not `{other}`"
        ))),
    }
}

/// The knowledge the chat has loaded: the organization's, and the team chat's team or the teams
/// mounted into a personal chat.
fn loaded(call: &WorkspaceCall<'_>) -> Vec<Scope> {
    let mut scopes = vec![Scope::Org];

    match &call.workspace.scope {
        ChatScope::Team { team_id } => scopes.push(Scope::Team {
            team_id: team_id.clone(),
        }),
        ChatScope::Personal { mounted_teams, .. } => {
            scopes.extend(mounted_teams.iter().map(|team_id| Scope::Team {
                team_id: team_id.clone(),
            }));
        }
        ChatScope::Org => {}
    }

    scopes
}

/// Whether this chat may read this knowledge. When a personal chat reads the knowledge of a team
/// its owner belongs to and `mount` is set, the team (with its knowledge, skills and MCP servers)
/// is mounted into the chat, with a notice in the conversation.
async fn admit(
    call: &WorkspaceCall<'_>,
    scope: &Scope,
    mount: bool,
) -> std::result::Result<(), ToolResult> {
    let workspace = call.workspace;

    if workspace.scope.loads(scope) {
        return Ok(());
    }

    match (&workspace.scope, scope) {
        (ChatScope::Personal { .. }, Scope::Team { team_id })
            if workspace.viewer.is_member(team_id) =>
        {
            if !mount || !workspace.mounted.lock().insert(team_id.clone()) {
                return Ok(());
            }

            match call
                .state
                .agent
                .chats
                .mount_team(&workspace.chat_id, &team_id.0)
                .await
            {
                Ok(()) => {
                    if let Some(interaction) = call.interaction {
                        interaction
                            .notice(json!({
                                "kind": "team_mounted",
                                "teamId": team_id.0,
                                "team": workspace.team_name(team_id),
                            }))
                            .await;
                    }
                }
                Err(error) => tracing::warn!(%error, "a team could not be mounted into a chat"),
            }

            Ok(())
        }
        (ChatScope::Personal { .. }, _) => Err(ToolResult::error(
            "a personal chat reads the knowledge of the teams its owner belongs to",
        )),
        (ChatScope::Org, _) => Err(ToolResult::error(
            "an organization automation reads only the organization's knowledge",
        )),
        _ => Err(ToolResult::error(
            "a team chat reads only the organization's knowledge and its own team's",
        )),
    }
}

fn describe(call: &WorkspaceCall<'_>, scope: &Scope) -> Value {
    match scope {
        Scope::Team { team_id } => {
            json!({ "scope": "team", "team": call.workspace.team_name(team_id) })
        }
        _ => json!({ "scope": "org" }),
    }
}

async fn list(call: &WorkspaceCall<'_>, scope: &Scope) -> Result<ToolResult> {
    let files = call
        .state
        .agent
        .knowledge
        .list(&call.ctx.iam_context().org_id, scope)
        .await?;

    let mut result = describe(call, scope);
    result["entryFile"] = json!(files.iter().any(|file| file.path == ENTRY_FILE));

    result["files"] = files
        .iter()
        .map(|file| {
            json!({
                "path": file.path,
                "description": file.outline.description,
                "sizeBytes": file.size_bytes,
                "verifiedAt": file.outline.verified_at.map(|at| at.0),
                "updatedAt": file.updated_at.0,
            })
        })
        .collect();

    result["findings"] = json!(health::check(&files, TimestampMicros::now()));
    Ok(ToolResult::json(result))
}

async fn read(call: &WorkspaceCall<'_>, scope: &Scope, args: &Args) -> Result<ToolResult> {
    let path = normalize_path(
        args.path
            .as_deref()
            .unwrap_or_default()
            .trim_start_matches('@'),
    )?;

    let file = call
        .state
        .agent
        .knowledge
        .get(&call.ctx.iam_context().org_id, scope, &path)
        .await?;

    let Some(file) = file else {
        return Ok(ToolResult::error(format!(
            "there is no knowledge file `{path}` here; list_knowledge lists the files"
        )));
    };

    let window = line_window(
        &file.content,
        args.offset.unwrap_or(1),
        args.limit.map(|limit| limit.min(MAX_READ_LINES)),
    );

    let mut result = describe(call, scope);
    result["path"] = json!(file.path);
    result["content"] = json!(window.text);
    result["firstLine"] = json!(window.first_line);
    result["lastLine"] = json!(window.last_line);
    result["totalLines"] = json!(window.total_lines);
    result["nextOffset"] = json!(window.next_offset);
    result["contentHash"] = json!(file.content_hash);
    result["sizeBytes"] = json!(file.size_bytes);
    result["updatedAt"] = json!(file.updated_at.0);

    if window.cut {
        result["lineCut"] = json!(true);
    }

    Ok(ToolResult::json(result))
}

async fn search(call: &WorkspaceCall<'_>, scopes: Vec<Scope>, args: &Args) -> Result<ToolResult> {
    let query = args.query.as_deref().unwrap_or_default().trim();

    if query.is_empty() {
        return Ok(ToolResult::error("say what to search for"));
    }

    let limit = args.limit.unwrap_or(SEARCH_DEFAULT).clamp(1, SEARCH_MAX);

    let hits = call
        .state
        .agent
        .knowledge
        .search(&call.ctx.iam_context().org_id, &scopes, query, limit)
        .await?;

    let hits = hits
        .iter()
        .map(|hit| {
            let mut entry = describe(call, &hit.scope);
            entry["path"] = json!(hit.path);
            entry["line"] = json!(hit.line);
            entry["heading"] = json!(hit.heading);
            entry["before"] = json!(hit.before);
            entry["text"] = json!(hit.text);
            entry["after"] = json!(hit.after);
            entry
        })
        .collect::<Vec<_>>();

    Ok(ToolResult::json(json!({ "query": query, "hits": hits })))
}
