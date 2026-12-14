// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! What a knowledge file says about itself: the description in its frontmatter (else its first
//! heading), the other files it points to with `@path`, the day it was last verified, and how many
//! lines mark a conflict. It is worked out when the file is written and kept with it, so a base can
//! be listed, catalogued and checked without reading every file again.

use chrono::{DateTime, NaiveDate, Utc};
use kernel::time::TimestampMicros;
use serde::{Deserialize, Serialize};

use super::normalize_path;

pub const MAX_DESCRIPTION_CHARS: usize = 300;
/// The mark of a line that holds two claims that disagree, as in `CONFLICT: the runbook says …`.
pub const CONFLICT_MARK: &str = "CONFLICT:";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Outline {
    /// The frontmatter's `description`, else the first heading.
    pub description: Option<String>,
    /// The `@path` references, normalized, in the order they first appear.
    pub references: Vec<String>,
    /// The frontmatter's `verified` day (`2026-11-02`), at midnight UTC.
    pub verified_at: Option<TimestampMicros>,
    /// Lines that carry [`CONFLICT_MARK`].
    pub conflicts: usize,
}

/// Works out the outline of a file's content.
pub fn outline(content: &str) -> Outline {
    let (front, body) = frontmatter(content);
    let field = |key: &str| front.as_ref().and_then(|front| text_field(front, key));

    let description = field("description")
        .or_else(|| first_heading(body))
        .map(|text| clip(&text, MAX_DESCRIPTION_CHARS));

    let verified_at = field("verified").and_then(|day| parse_day(&day));

    let mut references = Vec::new();

    for reference in references_in(body) {
        if !references.contains(&reference.path) {
            references.push(reference.path);
        }
    }

    let conflicts = prose_lines(body)
        .filter(|line| line.contains(CONFLICT_MARK))
        .count();

    Outline {
        description,
        references,
        verified_at,
        conflicts,
    }
}

/// Rewrites every `@from` in a file to `@to`; `None` when the file does not point to `from`.
pub fn relink(content: &str, from: &str, to: &str) -> Option<String> {
    let found = references_in(content)
        .into_iter()
        .filter(|reference| reference.path == from)
        .collect::<Vec<_>>();

    if found.is_empty() {
        return None;
    }

    let mut text = String::with_capacity(content.len() + found.len() * to.len());
    let mut at = 0;

    for reference in found {
        text.push_str(&content[at..reference.start]);
        text.push_str(to);
        at = reference.end;
    }

    text.push_str(&content[at..]);
    Some(text)
}

/// The frontmatter, when the file opens with one, and the rest of the file.
fn frontmatter(content: &str) -> (Option<serde_yaml::Mapping>, &str) {
    let text = content.trim_start_matches('\u{feff}');
    let Some(rest) = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
    else {
        return (None, text);
    };

    let mut offset = 0;

    for line in rest.split_inclusive('\n') {
        let bare = line.trim_end();

        if bare == "---" || bare == "..." {
            let front = serde_yaml::from_str::<serde_yaml::Mapping>(&rest[..offset]).ok();
            return (front, &rest[offset + line.len()..]);
        }

        offset += line.len();
    }

    (None, text)
}

fn text_field(front: &serde_yaml::Mapping, key: &str) -> Option<String> {
    let text = match front.get(key)? {
        serde_yaml::Value::String(text) => text.clone(),
        serde_yaml::Value::Number(number) => number.to_string(),
        _ => return None,
    };

    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.is_empty()).then_some(text)
}

fn parse_day(text: &str) -> Option<TimestampMicros> {
    if let Ok(day) = NaiveDate::parse_from_str(text.trim(), "%Y-%m-%d") {
        return Some(TimestampMicros::from_datetime(
            day.and_hms_opt(0, 0, 0)?.and_utc(),
        ));
    }

    DateTime::parse_from_rfc3339(text.trim())
        .ok()
        .map(|at| TimestampMicros::from_datetime(at.with_timezone(&Utc)))
}

fn first_heading(body: &str) -> Option<String> {
    prose_lines(body).find_map(|line| {
        let (_, text) = heading(line)?;
        (!text.is_empty()).then(|| text.to_string())
    })
}

/// A Markdown ATX heading: its level and its text.
pub(super) fn heading(line: &str) -> Option<(usize, &str)> {
    let trimmed = line.trim_start();

    if line.len() - trimmed.len() > 3 {
        return None;
    }

    let level = trimmed.chars().take_while(|&c| c == '#').count();
    let rest = &trimmed[level..];

    if !(1..=6).contains(&level) || !(rest.is_empty() || rest.starts_with([' ', '\t'])) {
        return None;
    }

    Some((level, rest.trim().trim_end_matches('#').trim_end()))
}

/// Whether a line opens or closes a fenced code block.
pub(super) fn is_fence(line: &str) -> bool {
    let trimmed = line.trim_start();
    line.len() - trimmed.len() <= 3 && (trimmed.starts_with("```") || trimmed.starts_with("~~~"))
}

/// The lines outside fenced code blocks.
fn prose_lines(body: &str) -> impl Iterator<Item = &str> {
    let mut fenced = false;

    body.lines().filter(move |line| {
        if is_fence(line) {
            fenced = !fenced;
            return false;
        }

        !fenced
    })
}

fn clip(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

/// An `@path` in the text: where the path sits (after the `@`) and the path normalized.
struct Reference {
    start: usize,
    end: usize,
    path: String,
}

/// The `@path` references outside fenced code blocks. A reference follows the start of a line or
/// a character that cannot be part of a name (so `ops@example.com` is not one), runs over letters,
/// digits, `-`, `_`, `.` and `/`, and holds a `.` or a `/` (so `@alice` is a mention, not a path).
fn references_in(content: &str) -> Vec<Reference> {
    let mut found = Vec::new();
    let mut fenced = false;
    let mut offset = 0;

    for line in content.split_inclusive('\n') {
        let start = offset;
        offset += line.len();

        if is_fence(line) {
            fenced = !fenced;
            continue;
        }

        if fenced {
            continue;
        }

        let mut previous: Option<char> = None;

        for (at, c) in line.char_indices() {
            let follows_name = previous
                .is_some_and(|p| p.is_ascii_alphanumeric() || matches!(p, '.' | '-' | '_' | '@'));
            previous = Some(c);

            if c != '@' || follows_name {
                continue;
            }

            let path_start = at + 1;
            let length = line[path_start..]
                .char_indices()
                .find(|&(_, c)| !(c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '/')))
                .map_or(line.len() - path_start, |(end, _)| end);
            let raw = line[path_start..path_start + length].trim_end_matches(['.', '/']);

            if !raw.contains(['.', '/']) {
                continue;
            }

            if let Ok(path) = normalize_path(raw) {
                found.push(Reference {
                    start: start + path_start,
                    end: start + path_start + raw.len(),
                    path,
                });
            }
        }
    }

    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_frontmatter_describes_the_file() {
        let file = "---\ndescription: |\n  What to do when\n  checkout fails\nverified: 2026-11-02\n---\n# Checkout\n";
        let outline = outline(file);

        assert_eq!(
            outline.description.as_deref(),
            Some("What to do when checkout fails")
        );
        assert_eq!(
            outline.verified_at,
            Some(TimestampMicros::from_secs(1_793_577_600))
        );
    }

    #[test]
    fn without_frontmatter_the_first_heading_describes_it() {
        assert_eq!(
            outline("```\n# not this\n```\n## Card declines ##\n").description,
            Some("Card declines".into())
        );
        assert_eq!(outline("plain text").description, None);
        // A block that is never closed is text.
        assert_eq!(
            outline("---\nnot: closed\n# Title").description,
            Some("Title".into())
        );
    }

    #[test]
    fn references_are_paths_not_mentions_or_mail() {
        let file = "- @services.md - what runs\n- see @runbooks/api-5xx.md.\n- ask @alice or ops@example.com\n见@运维/支付.md\n```\n@inside/code.md\n```\n@services.md again";

        assert_eq!(
            outline(file).references,
            vec!["services.md", "runbooks/api-5xx.md", "运维/支付.md"]
        );
    }

    #[test]
    fn conflicts_are_counted_outside_code() {
        let file = "CONFLICT: the runbook says 3 replicas, the chart 5\n```\nCONFLICT: no\n```\n";
        assert_eq!(outline(file).conflicts, 1);
    }

    #[test]
    fn relinking_rewrites_only_the_moved_path() {
        let file = "- @runbooks/api.md - API\n- @runbooks/api.md.bak\n- @runbooks/api.md.";

        assert_eq!(
            relink(file, "runbooks/api.md", "runbooks/http-api.md").as_deref(),
            Some("- @runbooks/http-api.md - API\n- @runbooks/api.md.bak\n- @runbooks/http-api.md.")
        );
        assert_eq!(relink(file, "missing.md", "x.md"), None);
    }
}
