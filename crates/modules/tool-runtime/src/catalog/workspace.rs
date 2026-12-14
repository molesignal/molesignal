// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

use serde_json::{Value, json};

use super::{BuiltinToolKind, open_output};
use crate::{RiskLevel, ToolSpec};

/// Knowledge, memory and the investigation record belong to the chat they are used in: which
/// team's knowledge it loads, whose memory it writes and which investigation it records all
/// follow from the chat. Only a Mole Agent run carries them out.
pub(super) fn spec(kind: BuiltinToolKind) -> ToolSpec {
    match kind {
        BuiltinToolKind::ListKnowledge => ToolSpec::read(
            kind.name(),
            "List the knowledge files of the organization or of a team: path, what each covers, size, when each was verified and changed, and findings worth a look (references to missing files, files MOLE.md does not lead to, conflicts, stale or long files). MOLE.md is the entry file that says what the others hold.",
            "platform",
            "knowledge",
            scope_schema(json!({}), &[]),
            open_output(),
            &[],
            &["Knowledge"],
        )
        .pinned()
        .mole_agent_only(),
        BuiltinToolKind::ReadKnowledge => ToolSpec::read(
            kind.name(),
            "Read a knowledge file by its path, such as runbooks/payments.md; paths written as @path in MOLE.md are knowledge files. A long file comes a window of lines at a time and opens with its summary: read the top first, then go on from nextOffset, or start at the line search_knowledge found. Returns contentHash, which edit_knowledge needs to write the file whole.",
            "platform",
            "knowledge",
            scope_schema(
                json!({
                    "path": {"type": "string", "maxLength": 512},
                    "offset": {"type": "integer", "minimum": 1, "description": "The first line to read, counting from 1. Defaults to 1."},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 2000, "description": "At most this many lines. Defaults to as many as fit in one read."}
                }),
                &["path"],
            ),
            open_output(),
            &[],
            &["Knowledge"],
        )
        .pinned()
        .mole_agent_only(),
        BuiltinToolKind::SearchKnowledge => ToolSpec::read(
            kind.name(),
            "Search the knowledge files for words, such as a service name or an error. A section matches when every word is in it, in the headings it sits under or in the file's path. Returns the best sections first, each with its file, line number, headings and the lines beside it; read on with read_knowledge from that line.",
            "platform",
            "knowledge",
            scope_schema(
                json!({
                    "query": {"type": "string", "maxLength": 200},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 50}
                }),
                &["query"],
            ),
            open_output(),
            &[],
            &["Knowledge"],
        )
        .pinned()
        .mole_agent_only(),
        BuiltinToolKind::EditKnowledge => ToolSpec::read(
            kind.name(),
            "Change, create or delete one knowledge file of this chat's scope: a team chat writes its team's knowledge, a personal chat the organization's. Change an existing file with edits, each replacing a piece of text that occurs exactly once; write a new file, or a short one you read in full, whole with content (an existing file needs the contentHash you read as baseHash). Explain in the chat which file you change and how before calling it; the person who asked confirms each change, and every change can be undone from the file's history.",
            "platform",
            "knowledge",
            json!({
                "type": "object",
                "required": ["path"],
                "properties": {
                    "path": {"type": "string", "maxLength": 512},
                    "edits": {
                        "type": "array",
                        "maxItems": 50,
                        "description": "Replacements applied in order. Each oldText must occur exactly once in the file: copy it exactly from what you read, with enough of the text around it.",
                        "items": {
                            "type": "object",
                            "required": ["oldText", "newText"],
                            "properties": {
                                "oldText": {"type": "string"},
                                "newText": {"type": "string"}
                            },
                            "additionalProperties": false
                        }
                    },
                    "content": {"type": "string", "description": "The whole content of a new file, or of an existing one you read in full."},
                    "baseHash": {"type": "string", "description": "The contentHash read_knowledge returned: the change is refused if the file changed since."},
                    "delete": {"type": "boolean", "description": "Delete the file instead of writing it."},
                    "summary": {"type": "string", "maxLength": 300, "description": "One sentence on what changes, shown in the confirmation."}
                },
                "additionalProperties": false
            }),
            open_output(),
            &[],
            &["Knowledge"],
        )
        .chat_record(RiskLevel::L1, false)
        .mole_agent_only(),
        BuiltinToolKind::Remember => ToolSpec::read(
            kind.name(),
            "Remember something for later chats when the person asks you to, or when you learn a lasting preference, procedure, fact or lesson. A personal chat writes the person's memory, a team chat the team's. A memory with the same name is replaced.",
            "platform",
            "memory",
            json!({
                "type": "object",
                "required": ["kind", "name", "description", "body"],
                "properties": {
                    "kind": {"type": "string", "enum": ["preference", "procedure", "fact", "lesson"]},
                    "name": {"type": "string", "maxLength": 120},
                    "description": {"type": "string", "maxLength": 300, "description": "One sentence that says when it applies."},
                    "body": {"type": "string", "maxLength": 4000}
                },
                "additionalProperties": false
            }),
            open_output(),
            &[],
            &["Memory"],
        )
        .chat_record(RiskLevel::L0, false)
        .pinned()
        .mole_agent_only(),
        BuiltinToolKind::Forget => ToolSpec::read(
            kind.name(),
            "Forget a memory of this chat's scope by its name, when the person asks you to or it turned out to be wrong.",
            "platform",
            "memory",
            json!({
                "type": "object",
                "required": ["name"],
                "properties": {"name": {"type": "string", "maxLength": 120}},
                "additionalProperties": false
            }),
            open_output(),
            &[],
            &["Memory"],
        )
        .chat_record(RiskLevel::L0, true)
        .pinned()
        .mole_agent_only(),
        BuiltinToolKind::ReadMemory => ToolSpec::read(
            kind.name(),
            "Read the body of a memory listed in the system prompt, by its name.",
            "platform",
            "memory",
            json!({
                "type": "object",
                "required": ["name"],
                "properties": {"name": {"type": "string", "maxLength": 120}},
                "additionalProperties": false
            }),
            open_output(),
            &[],
            &["Memory"],
        )
        .pinned()
        .mole_agent_only(),
        BuiltinToolKind::UpdateInvestigation => ToolSpec::read(
            kind.name(),
            "Record the investigation this chat belongs to: a step you took, a piece of evidence, a hypothesis and how well it holds, or the conclusion. The record is shown on the investigation page.",
            "platform",
            "investigation",
            json!({
                "type": "object",
                "required": ["record"],
                "properties": {
                    "record": {"type": "string", "enum": ["step", "evidence", "hypothesis", "conclusion"]},
                    "title": {"type": "string", "maxLength": 200, "description": "Step title, evidence label, or hypothesis statement."},
                    "summary": {"type": "string", "maxLength": 4000, "description": "What the step found, what the evidence shows, or the conclusion."},
                    "status": {"type": "string", "description": "Step: succeeded, failed or skipped. Hypothesis: proposed, testing, supported, insufficient_evidence or rejected."},
                    "confidence": {"type": "string", "enum": ["high", "medium", "low"]},
                    "factStatus": {"type": "string", "enum": ["verified", "inference", "suggestion", "unverified"]},
                    "tool": {"type": "string", "description": "The tool a step or evidence came from."},
                    "query": {"type": "string", "maxLength": 4000}
                },
                "additionalProperties": false
            }),
            open_output(),
            &[],
            &["Investigation"],
        )
        .chat_record(RiskLevel::L0, false)
        .mole_agent_only(),
        BuiltinToolKind::GetAgentInsights => ToolSpec::read(
            kind.name(),
            "Sum up how Mole Agent was used in this chat's scope over the last days: questions asked, how the answers ended, helpful and unhelpful ratings with their reasons, the tools called most and how often they failed, the skills used, and how the automations ran. A team chat covers its team; a personal chat covers the person and their teams. Read only.",
            "platform",
            "insights",
            json!({
                "type": "object",
                "properties": {
                    "days": {"type": "integer", "minimum": 1, "maximum": 90, "description": "How many days to look back. Defaults to 30."}
                },
                "additionalProperties": false
            }),
            open_output(),
            &[],
            &["Insights"],
        )
        .mole_agent_only(),
        _ => unreachable!("workspace catalog received a kind of another catalog"),
    }
}

/// `scope` and `team`, plus each tool's own parameters.
fn scope_schema(properties: Value, required: &[&str]) -> Value {
    let mut all = json!({
        "scope": {"type": "string", "enum": ["org", "team"], "description": "Whose knowledge: the organization's, or a team's. Defaults to this chat's team, else the organization."},
        "team": {"type": "string", "description": "Team name or id when scope is team."}
    });

    if let (Some(all), Value::Object(extra)) = (all.as_object_mut(), properties) {
        all.extend(extra);
    }

    json!({
        "type": "object",
        "required": required,
        "properties": all,
        "additionalProperties": false
    })
}
