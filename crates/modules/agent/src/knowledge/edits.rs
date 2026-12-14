// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Changing part of a file: each edit replaces a piece of text that occurs exactly once, so a long
//! file is changed without being written out whole.

use kernel::{Error, Result};
use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TextEdit {
    pub old_text: String,
    #[serde(default)]
    pub new_text: String,
}

/// Applies the edits in order, each to the text the ones before it left.
pub fn apply_edits(content: &str, edits: &[TextEdit]) -> Result<String> {
    let mut text = content.to_string();

    for (index, edit) in edits.iter().enumerate() {
        let number = index + 1;

        if edit.old_text.is_empty() {
            return Err(Error::invalid(format!(
                "edit {number} has no oldText to replace"
            )));
        }

        match text.matches(edit.old_text.as_str()).count() {
            1 => text = text.replacen(&edit.old_text, &edit.new_text, 1),
            0 => {
                return Err(Error::invalid(format!(
                    "the oldText of edit {number} is not in the file; read the file again and copy the text exactly"
                )));
            }
            count => {
                return Err(Error::invalid(format!(
                    "the oldText of edit {number} occurs {count} times; include more of the text around it"
                )));
            }
        }
    }

    Ok(text)
}

/// The edits as a short diff for the person who confirms them.
pub fn edits_preview(edits: &[TextEdit], max_chars: usize) -> String {
    let mut text = String::new();

    for edit in edits {
        for line in edit.old_text.lines() {
            text.push_str(&format!("- {line}\n"));
        }

        for line in edit.new_text.lines() {
            text.push_str(&format!("+ {line}\n"));
        }
    }

    match text.char_indices().nth(max_chars) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.trim_end().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(old: &str, new: &str) -> TextEdit {
        TextEdit {
            old_text: old.into(),
            new_text: new.into(),
        }
    }

    #[test]
    fn edits_apply_in_order() {
        let text = apply_edits(
            "replicas: 3\nowner: payments\n",
            &[
                edit("replicas: 3", "replicas: 5"),
                edit("5\n", "5 (since 2026-12)\n"),
            ],
        )
        .unwrap();

        assert_eq!(text, "replicas: 5 (since 2026-12)\nowner: payments\n");
    }

    #[test]
    fn an_edit_must_match_exactly_once() {
        let missing = apply_edits("a b a", &[edit("c", "d")]).unwrap_err();
        assert!(missing.to_string().contains("not in the file"));

        let twice = apply_edits("a b a", &[edit("a", "d")]).unwrap_err();
        assert!(twice.to_string().contains("occurs 2 times"));

        assert!(apply_edits("a", &[edit("", "d")]).is_err());
    }

    #[test]
    fn the_preview_reads_as_a_diff() {
        assert_eq!(
            edits_preview(&[edit("replicas: 3", "replicas: 5")], 600),
            "- replicas: 3\n+ replicas: 5"
        );
        assert!(edits_preview(&[edit(&"x".repeat(50), "")], 10).ends_with('…'));
    }
}
