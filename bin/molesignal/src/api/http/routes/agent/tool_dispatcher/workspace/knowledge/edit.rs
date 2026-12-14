// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! `edit_knowledge`: a team chat writes its team's knowledge, a personal chat the organization's.
//!
//! A file is changed by `edits` (each replaces a piece of text that occurs once) or written whole
//! with `content`. Writing an existing file whole needs the `contentHash` read with it, and only a
//! file short enough to be read in one go may be written whole: a model that read part of a long
//! file and wrote it back would drop the rest. Every change is a revision of the file, so it can be
//! undone from the knowledge page.

use agent::{
    knowledge::{
        Expect, KnowledgeAuthor, KnowledgeFile, KnowledgeWrite, check_content, content_hash,
        edits::{TextEdit, apply_edits, edits_preview},
        normalize_path,
        reading::READ_BYTES,
    },
    scope::Scope,
};
use kernel::Result;
use serde::Deserialize;
use serde_json::json;
use tool_runtime::{RiskLevel, ToolResult};

use super::{WorkspaceCall, describe};
use crate::api::http::routes::{activity_audit, agent::tool_dispatcher::session};

/// At most this much of the change is shown to the person who confirms it.
const PREVIEW_CHARS: usize = 600;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct EditArgs {
    path: String,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    edits: Vec<TextEdit>,
    #[serde(default)]
    base_hash: Option<String>,
    #[serde(default)]
    delete: bool,
    #[serde(default)]
    summary: Option<String>,
}

/// What the call is to do, once its arguments are checked against the file as it is.
#[derive(Debug)]
enum Change {
    Write {
        content: String,
        expect: Expect,
        preview: String,
    },
    Delete,
}

pub(super) async fn edit(call: &WorkspaceCall<'_>, args: EditArgs) -> Result<ToolResult> {
    let workspace = call.workspace;

    let scope = workspace
        .scope
        .team_id()
        .map_or(Scope::Org, |team_id| Scope::Team {
            team_id: team_id.clone(),
        });

    // Under the "suggest only" and "read only" execution policies nothing is changed.
    if !call.ctx.execution_policy().allows_approval_request() {
        return Ok(ToolResult::error(
            "this chat's execution policy does not allow changes; switch it with /policy approval or /policy auto",
        ));
    }

    if !workspace.viewer.can_edit(&scope) {
        return Ok(ToolResult::error(
            "a personal chat writes the organization's knowledge, which needs agent.manage; open a team chat to write a team's knowledge",
        ));
    }

    let path = match normalize_path(args.path.trim_start_matches('@')) {
        Ok(path) => path,
        Err(error) => return Ok(ToolResult::error(error.to_string())),
    };

    let org_id = &call.ctx.iam_context().org_id;
    let store = &call.state.agent.knowledge;
    let current = store.get(org_id, &scope, &path).await?;

    let change = match plan(&path, current.as_ref(), &args) {
        Ok(change) => change,
        Err(message) => return Ok(ToolResult::error(message)),
    };

    // The confirmation card says which file changes and how.
    let mut shown = describe(call, &scope);
    shown["path"] = json!(path);
    shown["summary"] = json!(args.summary.as_deref().unwrap_or_default());

    match &change {
        Change::Write {
            content, preview, ..
        } => {
            shown["delete"] = json!(false);
            shown["sizeBytes"] = json!(content.len());
            shown["preview"] = json!(preview);
        }
        Change::Delete => shown["delete"] = json!(true),
    }

    // "Auto" does not ask before a change (every change is a revision that can be restored) but
    // still asks before a deletion; bypass permissions asks for neither.
    let skip = call
        .ctx
        .execution_policy()
        .skips_confirmation(matches!(change, Change::Delete));

    if !skip
        && let Err(result) =
            session::confirmation(call.interaction, "edit_knowledge", &shown, RiskLevel::L1).await
    {
        return Ok(result);
    }

    let author = KnowledgeAuthor {
        user: call.ctx.iam_context().user_id.clone(),
        chat: Some(workspace.chat_id.clone()),
    };

    let mut result = describe(call, &scope);
    result["path"] = json!(path);

    let outcome = match change {
        Change::Write {
            content, expect, ..
        } => {
            let hash = content_hash(&content);
            let write = KnowledgeWrite {
                path: path.clone(),
                content,
                expect,
            };

            result["contentHash"] = json!(hash);

            store
                .put(org_id, &scope, &[write], &author)
                .await
                .map(|()| "written")
        }
        Change::Delete => store
            .delete(org_id, &scope, &path, &author)
            .await
            .map(|_| "deleted"),
    };

    let action = match outcome {
        Ok(action) => action,
        Err(error) => return Ok(ToolResult::error(error.to_string())),
    };

    activity_audit::record(
        call.state,
        call.ctx.iam_context(),
        "agent.knowledge.changed",
        "agent_knowledge",
        &scope.key(),
        json!({ "path": path, "action": action, "chatId": workspace.chat_id.0 }),
    )
    .await;

    result[action] = json!(true);
    Ok(ToolResult::json(result))
}

/// Checks the arguments against the file as it is now; the error is the message for the model.
fn plan(
    path: &str,
    current: Option<&KnowledgeFile>,
    args: &EditArgs,
) -> std::result::Result<Change, String> {
    let given = [args.delete, args.content.is_some(), !args.edits.is_empty()]
        .iter()
        .filter(|given| **given)
        .count();

    if given != 1 {
        return Err(
            "give exactly one of: edits (to change parts of the file), content (to write it whole), or delete"
                .into(),
        );
    }

    if let (Some(hash), Some(file)) = (&args.base_hash, current)
        && *hash != file.content_hash
    {
        return Err(format!(
            "`{path}` changed since you read it; read it again before you change it"
        ));
    }

    if args.delete {
        return match current {
            Some(_) => Ok(Change::Delete),
            None => Err(format!("there is no knowledge file `{path}` to delete")),
        };
    }

    if !args.edits.is_empty() {
        let Some(file) = current else {
            return Err(format!(
                "there is no knowledge file `{path}` to edit; write a new file with content"
            ));
        };

        let content = apply_edits(&file.content, &args.edits).map_err(|error| error.to_string())?;
        check_content(&content).map_err(|error| error.to_string())?;

        return Ok(Change::Write {
            content,
            expect: Expect::Hash(file.content_hash.clone()),
            preview: edits_preview(&args.edits, PREVIEW_CHARS),
        });
    }

    let content = args.content.clone().unwrap_or_default();
    check_content(&content).map_err(|error| error.to_string())?;
    let preview = content.chars().take(PREVIEW_CHARS).collect::<String>();

    let Some(file) = current else {
        return Ok(Change::Write {
            content,
            expect: Expect::Absent,
            preview,
        });
    };

    if file.size_bytes as usize > READ_BYTES {
        return Err(format!(
            "`{path}` is too long to write whole; change it with edits"
        ));
    }

    if args.base_hash.is_none() {
        return Err(format!(
            "`{path}` exists; read it first and pass its contentHash as baseHash, or change it with edits"
        ));
    }

    Ok(Change::Write {
        content,
        expect: Expect::Hash(file.content_hash.clone()),
        preview,
    })
}

#[cfg(test)]
mod tests {
    use agent::knowledge::Outline;
    use kernel::{ids::Id, time::TimestampMicros};

    use super::*;

    fn file(content: &str) -> KnowledgeFile {
        KnowledgeFile {
            org_id: Id::from_string("org"),
            scope: Scope::Org,
            path: "runbooks/api.md".into(),
            content: content.into(),
            size_bytes: content.len() as i64,
            content_hash: content_hash(content),
            outline: Outline::default(),
            created_by: Id::from_string("dev"),
            updated_by: Id::from_string("dev"),
            created_at: TimestampMicros(0),
            updated_at: TimestampMicros(0),
        }
    }

    fn args(value: serde_json::Value) -> EditArgs {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn edits_change_part_of_an_existing_file() {
        let current = file("replicas: 3\n");
        let change = plan(
            "runbooks/api.md",
            Some(&current),
            &args(json!({
                "path": "runbooks/api.md",
                "edits": [{"oldText": "3", "newText": "5"}]
            })),
        )
        .unwrap();

        let Change::Write {
            content, expect, ..
        } = change
        else {
            panic!("expected a write");
        };

        assert_eq!(content, "replicas: 5\n");
        assert_eq!(expect, Expect::Hash(current.content_hash));
    }

    #[test]
    fn an_existing_file_is_written_whole_only_from_what_was_read() {
        let current = file("old\n");
        let whole = json!({ "path": "runbooks/api.md", "content": "new\n" });

        let refused = plan("runbooks/api.md", Some(&current), &args(whole.clone()));
        assert!(refused.unwrap_err().contains("pass its contentHash"));

        let mut read = whole;
        read["baseHash"] = json!(current.content_hash);
        assert!(plan("runbooks/api.md", Some(&current), &args(read.clone())).is_ok());

        let long = file(&"x\n".repeat(READ_BYTES));
        read["baseHash"] = json!(long.content_hash);
        let refused = plan("runbooks/api.md", Some(&long), &args(read));
        assert!(refused.unwrap_err().contains("too long to write whole"));
    }

    #[test]
    fn a_stale_read_is_refused() {
        let current = file("now\n");
        let stale = plan(
            "runbooks/api.md",
            Some(&current),
            &args(json!({ "path": "runbooks/api.md", "delete": true, "baseHash": "old" })),
        );

        assert!(stale.unwrap_err().contains("changed since you read it"));
    }

    #[test]
    fn a_new_file_is_created_only_where_none_is() {
        let change = plan(
            "runbooks/new.md",
            None,
            &args(json!({ "path": "runbooks/new.md", "content": "# New\n" })),
        )
        .unwrap();

        assert!(matches!(
            change,
            Change::Write {
                expect: Expect::Absent,
                ..
            }
        ));

        let both = args(json!({ "path": "a.md", "content": "x", "delete": true }));
        assert!(
            plan("a.md", None, &both)
                .unwrap_err()
                .contains("exactly one")
        );
    }
}
