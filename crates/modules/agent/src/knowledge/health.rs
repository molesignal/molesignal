// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Checking a knowledge base from its files' outlines: references to files that are not there,
//! files nothing leads to from MOLE.md, files too long to read at once, lines marked as conflicts,
//! and facts not verified for a long time. A finding is a lead for the person or for Mole Agent
//! to look at, not a fault in itself.

use std::collections::{BTreeSet, HashSet};

use kernel::time::TimestampMicros;
use serde::Serialize;

use super::{ENTRY_FILE, KnowledgeFileMeta, reading::READ_BYTES};

/// A file not verified (or, without a `verified` day, not changed) for this many days is stale.
pub const STALE_DAYS: i64 = 180;
const DAY_MICROS: i64 = 86_400 * 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingKind {
    /// The base has files but no MOLE.md.
    EntryMissing,
    /// `path` points to `target`, which is not there.
    BrokenReference,
    /// `count` lines of `path` are marked `CONFLICT:`.
    Conflicts,
    /// `path` was last verified (or changed) at `at`, more than [`STALE_DAYS`] ago.
    Stale,
    /// `path` is longer than one read.
    Large,
    /// A Markdown file with neither a frontmatter description nor a heading.
    NoDescription,
    /// Nothing leads to `path` from MOLE.md.
    NotInEntry,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Finding {
    pub kind: FindingKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<TimestampMicros>,
}

impl Finding {
    fn new(kind: FindingKind, path: Option<&str>) -> Self {
        Self {
            kind,
            path: path.map(str::to_string),
            target: None,
            count: None,
            at: None,
        }
    }
}

/// Where a reference written in `from` leads: a path from the base's root, else from the folder
/// `from` is in. `None` when neither is a file of the base.
pub fn resolve(from: &str, target: &str, paths: &HashSet<&str>) -> Option<String> {
    if paths.contains(target) {
        return Some(target.to_string());
    }

    let folder = from.rsplit_once('/').map(|(folder, _)| folder)?;
    let relative = format!("{folder}/{target}");

    paths.contains(relative.as_str()).then_some(relative)
}

/// The files MOLE.md leads to, directly or through the files it points to, MOLE.md included.
/// Empty when there is no MOLE.md.
pub fn reachable_from_entry(files: &[KnowledgeFileMeta]) -> HashSet<String> {
    let paths = files
        .iter()
        .map(|file| file.path.as_str())
        .collect::<HashSet<_>>();
    let mut reached = HashSet::new();

    if !paths.contains(ENTRY_FILE) {
        return reached;
    }

    let mut queue = vec![ENTRY_FILE.to_string()];

    while let Some(path) = queue.pop() {
        if !reached.insert(path.clone()) {
            continue;
        }

        let Some(file) = files.iter().find(|file| file.path == path) else {
            continue;
        };

        for target in &file.outline.references {
            if let Some(next) = resolve(&file.path, target, &paths) {
                queue.push(next);
            }
        }
    }

    reached
}

/// The files nothing leads to from MOLE.md; every file but MOLE.md when there is none.
pub fn unlisted(files: &[KnowledgeFileMeta]) -> Vec<&KnowledgeFileMeta> {
    let reached = reachable_from_entry(files);

    files
        .iter()
        .filter(|file| file.path != ENTRY_FILE && !reached.contains(&file.path))
        .collect()
}

/// Everything worth a look in a base, most pressing first.
pub fn check(files: &[KnowledgeFileMeta], now: TimestampMicros) -> Vec<Finding> {
    if files.is_empty() {
        return Vec::new();
    }

    let paths = files
        .iter()
        .map(|file| file.path.as_str())
        .collect::<HashSet<_>>();
    let entry = paths.contains(ENTRY_FILE);
    let mut findings = Vec::new();

    if !entry {
        findings.push(Finding::new(FindingKind::EntryMissing, None));
    }

    for file in files {
        let broken = file
            .outline
            .references
            .iter()
            .filter(|target| resolve(&file.path, target, &paths).is_none())
            .collect::<BTreeSet<_>>();

        for target in broken {
            findings.push(Finding {
                target: Some(target.clone()),
                ..Finding::new(FindingKind::BrokenReference, Some(&file.path))
            });
        }
    }

    for file in files.iter().filter(|file| file.outline.conflicts > 0) {
        findings.push(Finding {
            count: Some(file.outline.conflicts),
            ..Finding::new(FindingKind::Conflicts, Some(&file.path))
        });
    }

    for file in files {
        let at = file.outline.verified_at.unwrap_or(file.updated_at);

        if now.0 - at.0 > STALE_DAYS * DAY_MICROS {
            findings.push(Finding {
                at: Some(at),
                ..Finding::new(FindingKind::Stale, Some(&file.path))
            });
        }
    }

    for file in files
        .iter()
        .filter(|file| file.size_bytes as usize > READ_BYTES)
    {
        findings.push(Finding::new(FindingKind::Large, Some(&file.path)));
    }

    for file in files {
        if is_markdown(&file.path) && file.outline.description.is_none() {
            findings.push(Finding::new(FindingKind::NoDescription, Some(&file.path)));
        }
    }

    if entry {
        for file in unlisted(files) {
            findings.push(Finding::new(FindingKind::NotInEntry, Some(&file.path)));
        }
    }

    findings
}

fn is_markdown(path: &str) -> bool {
    let lower = path.to_lowercase();
    [".md", ".markdown", ".mdx"]
        .iter()
        .any(|extension| lower.ends_with(extension))
}

#[cfg(test)]
mod tests {
    use kernel::ids::Id;

    use super::*;
    use crate::knowledge::outline::outline;

    fn file(path: &str, content: &str, days_ago: i64) -> KnowledgeFileMeta {
        KnowledgeFileMeta {
            path: path.into(),
            size_bytes: content.len() as i64,
            outline: outline(content),
            updated_by: Id::from_string("dev"),
            updated_at: TimestampMicros(NOW - days_ago * DAY_MICROS),
        }
    }

    const NOW: i64 = 1_800_000_000_000_000;

    #[test]
    fn mole_md_leads_through_the_files_it_points_to() {
        let files = [
            file("MOLE.md", "# Acme\n- @runbooks/index.md\n", 1),
            file("runbooks/index.md", "# Runbooks\n- @api.md\n", 1),
            file("runbooks/api.md", "# API\n", 1),
            file("services.md", "# Services\n", 1),
        ];

        let reached = reachable_from_entry(&files);
        assert!(reached.contains("runbooks/api.md"));

        let unlisted = unlisted(&files)
            .into_iter()
            .map(|file| file.path.as_str())
            .collect::<Vec<_>>();
        assert_eq!(unlisted, vec!["services.md"]);
    }

    #[test]
    fn without_mole_md_every_file_is_unlisted() {
        let files = [file("a.md", "# A", 1), file("b.md", "# B", 1)];
        assert_eq!(unlisted(&files).len(), 2);
    }

    #[test]
    fn the_check_names_what_to_look_at() {
        let files = [
            file("MOLE.md", "# Acme\n- @gone.md\n- @old.md\n", 1),
            file(
                "old.md",
                "---\ndescription: Old\nverified: 2020-01-01\n---\nCONFLICT: 3 or 5\n",
                1,
            ),
            file("notes.md", "no heading", 400),
            file("big.txt", &"x".repeat(READ_BYTES + 1), 1),
        ];

        let kinds = check(&files, TimestampMicros(NOW))
            .into_iter()
            .map(|finding| (finding.kind, finding.path, finding.target))
            .collect::<Vec<_>>();

        assert_eq!(
            kinds,
            vec![
                (
                    FindingKind::BrokenReference,
                    Some("MOLE.md".into()),
                    Some("gone.md".into())
                ),
                (FindingKind::Conflicts, Some("old.md".into()), None),
                (FindingKind::Stale, Some("old.md".into()), None),
                (FindingKind::Stale, Some("notes.md".into()), None),
                (FindingKind::Large, Some("big.txt".into()), None),
                (FindingKind::NoDescription, Some("notes.md".into()), None),
                (FindingKind::NotInEntry, Some("notes.md".into()), None),
                (FindingKind::NotInEntry, Some("big.txt".into()), None),
            ]
        );
    }

    #[test]
    fn a_base_without_mole_md_says_so_first() {
        let findings = check(&[file("a.md", "# A", 1)], TimestampMicros(NOW));
        assert_eq!(findings[0].kind, FindingKind::EntryMissing);
        assert!(check(&[], TimestampMicros(NOW)).is_empty());
    }
}
