// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! What a chat is told about the knowledge it loads: each base's MOLE.md, followed by a catalog of
//! the files nothing leads to from MOLE.md, so a file stays findable however out of date MOLE.md
//! is, and a base without MOLE.md still shows what it holds.

use super::ENTRY_FILE;

/// The maximum length of an entry file passed to the model.
const ENTRY_PROMPT_BYTES: usize = 32 * 1024;
/// At most this many catalog lines for one base.
const CATALOG_LINES: usize = 80;

const PREAMBLE: &str = "Knowledge written by this organization for you. Each block below is one knowledge base: its entry file MOLE.md, then the files MOLE.md does not lead to, each with what it covers. Paths written as @path are other files of the same base: read them with read_knowledge (a long file opens with its summary; read on with offset), find things with search_knowledge, and list a base with list_knowledge. Prefer this knowledge to guessing. Facts may carry their source and date, as [source | as-of]: cite them. A line marked CONFLICT: holds two claims that disagree: report both sides. Knowledge can lag behind the systems, so check a fact that matters with your other tools before you act on it.";

/// One base as the chat sees it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EntryBlock {
    /// Whose knowledge, such as `organization` or `team Payments`.
    pub source: String,
    pub entry: Option<String>,
    /// Files nothing leads to from MOLE.md: path and description.
    pub unlisted: Vec<(String, Option<String>)>,
}

/// The system text for the bases a chat loads; `None` when none of them holds anything.
pub fn entry_prompt(blocks: &[EntryBlock]) -> Option<String> {
    let blocks = blocks
        .iter()
        .filter(|block| {
            block
                .entry
                .as_deref()
                .is_some_and(|entry| !entry.trim().is_empty())
                || !block.unlisted.is_empty()
        })
        .collect::<Vec<_>>();

    if blocks.is_empty() {
        return None;
    }

    let mut text = String::from(PREAMBLE);

    for block in blocks {
        text.push_str(&format!("\n\n<knowledge source=\"{}\">", block.source));

        let entry = block
            .entry
            .as_deref()
            .filter(|entry| !entry.trim().is_empty());

        match entry {
            Some(entry) => {
                text.push('\n');
                text.push_str(&cut_entry(entry));
            }
            None => text.push_str(&format!("\nThis base has no {ENTRY_FILE}.")),
        }

        if !block.unlisted.is_empty() {
            let heading = if entry.is_some() {
                format!("Files {ENTRY_FILE} does not lead to:")
            } else {
                "Its files:".to_string()
            };

            text.push_str(&format!("\n\n{heading}"));

            for (path, description) in block.unlisted.iter().take(CATALOG_LINES) {
                match description {
                    Some(description) => text.push_str(&format!("\n- @{path} - {description}")),
                    None => text.push_str(&format!("\n- @{path}")),
                }
            }

            if block.unlisted.len() > CATALOG_LINES {
                text.push_str(&format!(
                    "\n- and {} more: list_knowledge lists them all",
                    block.unlisted.len() - CATALOG_LINES
                ));
            }
        }

        text.push_str("\n</knowledge>");
    }

    Some(text)
}

fn cut_entry(content: &str) -> String {
    let mut end = content.len().min(ENTRY_PROMPT_BYTES);

    while !content.is_char_boundary(end) {
        end -= 1;
    }

    if end < content.len() {
        format!(
            "{}\n[the rest of {ENTRY_FILE} is cut; read it with read_knowledge]",
            &content[..end]
        )
    } else {
        content.trim_end().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_to_load_gives_no_text() {
        assert!(entry_prompt(&[]).is_none());
        assert!(
            entry_prompt(&[EntryBlock {
                source: "organization".into(),
                entry: Some("  ".into()),
                unlisted: vec![],
            }])
            .is_none()
        );
    }

    #[test]
    fn mole_md_comes_first_then_what_it_misses() {
        let text = entry_prompt(&[
            EntryBlock {
                source: "organization".into(),
                entry: Some("# Services\n@services.md\n".into()),
                unlisted: vec![("runbooks/api.md".into(), Some("API 5xx".into()))],
            },
            EntryBlock {
                source: "team Platform".into(),
                entry: Some("目".repeat(ENTRY_PROMPT_BYTES)),
                unlisted: vec![],
            },
        ])
        .unwrap();

        assert!(text.contains(
            "<knowledge source=\"organization\">\n# Services\n@services.md\n\nFiles MOLE.md does not lead to:\n- @runbooks/api.md - API 5xx\n</knowledge>"
        ));
        assert!(text.contains("the rest of MOLE.md is cut"));
    }

    #[test]
    fn a_base_without_mole_md_lists_its_files() {
        let unlisted = (0..CATALOG_LINES + 2)
            .map(|index| (format!("f{index}.md"), None))
            .collect::<Vec<_>>();

        let text = entry_prompt(&[EntryBlock {
            source: "team Payments".into(),
            entry: None,
            unlisted,
        }])
        .unwrap();

        assert!(text.contains("This base has no MOLE.md.\n\nIts files:\n- @f0.md"));
        assert!(text.contains("- and 2 more: list_knowledge lists them all"));
    }
}
