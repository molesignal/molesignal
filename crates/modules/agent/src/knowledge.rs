// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Knowledge: one base for the organization and one for each team.
//!
//! A knowledge base is a set of UTF-8 text files, optionally organized into subdirectories. The
//! entry file [`ENTRY_FILE`] loads automatically in sessions with a catalog of the files it does
//! not lead to; it holds a directory listing and a one-sentence guide, using `@path` to point to
//! other files, and tools read the other files as needed. Each file is limited to
//! [`MAX_FILE_BYTES`], and each base is limited to [`MAX_TOTAL_BYTES`] and [`MAX_FILES`] files;
//! files or directories starting with `.` are not accepted. Organization knowledge holds
//! cross-team conventions; team knowledge holds the team's services, on-call handbooks, and
//! upstream and downstream dependencies.
//!
//! Every change keeps a revision, deleted files included, so a change made by a person or by
//! Mole Agent can be looked at and undone.

use async_trait::async_trait;
use kernel::{Error, Result, ids::Id, time::TimestampMicros};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::scope::Scope;

pub mod edits;
pub mod health;
pub mod outline;
pub mod prompt;
pub mod reading;
pub mod search;

pub use outline::Outline;

/// The entry file.
pub const ENTRY_FILE: &str = "MOLE.md";
pub const MAX_FILE_BYTES: usize = 1024 * 1024;
pub const MAX_TOTAL_BYTES: usize = 5 * 1024 * 1024;
pub const MAX_FILES: usize = 200;
pub const MAX_PATH_CHARS: usize = 512;
/// At most this many revisions are kept for one path.
pub const MAX_REVISIONS: usize = 30;
/// Revisions older than this many days are dropped; the files themselves stay.
pub const REVISION_DAYS: i64 = 180;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeFile {
    pub org_id: Id,
    pub scope: Scope,
    pub path: String,
    pub content: String,
    pub size_bytes: i64,
    pub content_hash: String,
    pub outline: Outline,
    pub created_by: Id,
    pub updated_by: Id,
    pub created_at: TimestampMicros,
    pub updated_at: TimestampMicros,
}

/// A file without its content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeFileMeta {
    pub path: String,
    pub size_bytes: i64,
    pub outline: Outline,
    pub updated_by: Id,
    pub updated_at: TimestampMicros,
}

/// An overview of a knowledge base.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeBase {
    pub scope: Scope,
    pub files: i64,
    pub bytes: i64,
    /// The entry file's last modification time; empty if there is no entry file.
    pub entry_updated_at: Option<TimestampMicros>,
    /// How many findings [`health::check`] has for the base.
    pub findings: i64,
    pub updated_at: Option<TimestampMicros>,
}

/// A section found by search: its best line, the headings it sits under and the lines beside it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnowledgeHit {
    pub scope: Scope,
    pub path: String,
    /// Counts from 1.
    pub line: usize,
    pub text: String,
    pub heading: Option<String>,
    pub before: Option<String>,
    pub after: Option<String>,
    pub score: u32,
}

/// What a write expects to find, so a change made from an old copy is refused instead of
/// overwriting what someone wrote in the meantime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expect {
    /// Create or replace, whatever is there.
    Any,
    /// Create only: the path must be free.
    Absent,
    /// Replace only the version with this content hash.
    Hash(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct KnowledgeWrite {
    pub path: String,
    pub content: String,
    pub expect: Expect,
}

impl KnowledgeWrite {
    pub fn any(path: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            content: content.into(),
            expect: Expect::Any,
        }
    }
}

/// Who changes knowledge: the person, and the Mole Agent chat when the change was made in one.
#[derive(Debug, Clone, PartialEq)]
pub struct KnowledgeAuthor {
    pub user: Id,
    pub chat: Option<Id>,
}

impl KnowledgeAuthor {
    pub fn person(user: &Id) -> Self {
        Self {
            user: user.clone(),
            chat: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RevisionAction {
    Created,
    Updated,
    Deleted,
    Renamed,
    Restored,
}

impl RevisionAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Updated => "updated",
            Self::Deleted => "deleted",
            Self::Renamed => "renamed",
            Self::Restored => "restored",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "created" => Self::Created,
            "updated" => Self::Updated,
            "deleted" => Self::Deleted,
            "renamed" => Self::Renamed,
            "restored" => Self::Restored,
            _ => return None,
        })
    }
}

/// One change of a file: the content after it (for a deletion, the content deleted).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeRevision {
    pub id: Id,
    pub path: String,
    pub action: RevisionAction,
    pub size_bytes: i64,
    pub content_hash: String,
    /// The path before a rename.
    pub previous_path: Option<String>,
    pub chat_id: Option<Id>,
    pub created_by: Id,
    pub created_at: TimestampMicros,
    /// Only when one revision is read.
    pub content: Option<String>,
}

/// Validates and normalizes a path: separated by `/`, with no leading `/`, empty segments, `.`,
/// `..`, or segments starting with `.`.
pub fn normalize_path(raw: &str) -> Result<String> {
    let path = raw.trim().trim_start_matches("./").replace('\\', "/");
    let path = path.trim_matches('/');

    if path.is_empty() {
        return Err(Error::invalid("a knowledge file needs a path"));
    }

    if path.chars().count() > MAX_PATH_CHARS {
        return Err(Error::invalid(format!(
            "a knowledge path is at most {MAX_PATH_CHARS} characters"
        )));
    }

    for segment in path.split('/') {
        if segment.is_empty() || segment.starts_with('.') {
            return Err(Error::invalid(format!(
                "`{raw}` is not a knowledge path: no empty segments and nothing starting with a dot"
            )));
        }

        if segment.chars().any(|c| c.is_control()) {
            return Err(Error::invalid(
                "a knowledge path cannot hold control characters",
            ));
        }
    }

    Ok(path.to_string())
}

/// Checks whether file content is accepted: within the per-file limit and text (no NUL).
pub fn check_content(content: &str) -> Result<()> {
    if content.len() > MAX_FILE_BYTES {
        return Err(Error::invalid(format!(
            "a knowledge file is at most {} KiB",
            MAX_FILE_BYTES / 1024
        )));
    }

    if content.contains('\0') {
        return Err(Error::invalid("a knowledge file must be text"));
    }

    Ok(())
}

/// Checks that the knowledge base remains within quota after the write.
/// `files` and `bytes` are the totals after the write.
pub fn check_quota(files: usize, bytes: usize) -> Result<()> {
    if files > MAX_FILES {
        return Err(Error::invalid(format!(
            "a knowledge base holds at most {MAX_FILES} files"
        )));
    }

    if bytes > MAX_TOTAL_BYTES {
        return Err(Error::invalid(format!(
            "a knowledge base holds at most {} MiB",
            MAX_TOTAL_BYTES / 1024 / 1024
        )));
    }

    Ok(())
}

/// The hash a file's version is known by: SHA-256 of its content, in hex.
pub fn content_hash(content: &str) -> String {
    hex::encode(Sha256::digest(content.as_bytes()))
}

#[async_trait]
pub trait KnowledgeStore: Send + Sync {
    /// Overviews of all knowledge bases in the organization that contain files.
    async fn bases(&self, org_id: &Id) -> Result<Vec<KnowledgeBase>>;
    async fn list(&self, org_id: &Id, scope: &Scope) -> Result<Vec<KnowledgeFileMeta>>;
    async fn get(&self, org_id: &Id, scope: &Scope, path: &str) -> Result<Option<KnowledgeFile>>;
    /// Writes a set of files (creating or replacing them), each with a revision unless its
    /// content is unchanged. Nothing is written when the base would go over its quota or a
    /// file is not as its [`Expect`] says (a conflict).
    async fn put(
        &self,
        org_id: &Id,
        scope: &Scope,
        files: &[KnowledgeWrite],
        author: &KnowledgeAuthor,
    ) -> Result<()>;
    /// Deletes a file, or a folder with every file in it; returns the paths deleted. Their
    /// revisions are kept, so they can be restored.
    async fn delete(
        &self,
        org_id: &Id,
        scope: &Scope,
        path: &str,
        author: &KnowledgeAuthor,
    ) -> Result<Vec<String>>;
    /// Renames or moves a file to another directory, taking its history along, and rewrites
    /// `@from` into `@to` in the other files of the base; returns the files rewritten. Reports a
    /// conflict if the destination file already exists.
    async fn rename(
        &self,
        org_id: &Id,
        scope: &Scope,
        from: &str,
        to: &str,
        author: &KnowledgeAuthor,
    ) -> Result<Vec<String>>;
    /// Searches files in these scopes, returning at most `limit` sections, best first.
    async fn search(
        &self,
        org_id: &Id,
        scopes: &[Scope],
        query: &str,
        limit: usize,
    ) -> Result<Vec<KnowledgeHit>>;
    /// The revisions of a path, newest first, without their content.
    async fn history(
        &self,
        org_id: &Id,
        scope: &Scope,
        path: &str,
    ) -> Result<Vec<KnowledgeRevision>>;
    /// One revision with its content.
    async fn revision(
        &self,
        org_id: &Id,
        scope: &Scope,
        id: &Id,
    ) -> Result<Option<KnowledgeRevision>>;
    /// The last deletion of every path that is not there now, newest first, without content.
    async fn deleted(&self, org_id: &Id, scope: &Scope) -> Result<Vec<KnowledgeRevision>>;
    /// Writes a revision's content back at its path; returns the path.
    async fn restore(
        &self,
        org_id: &Id,
        scope: &Scope,
        id: &Id,
        author: &KnowledgeAuthor,
    ) -> Result<String>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_relative_and_never_hidden() {
        assert_eq!(
            normalize_path("/runbooks/payments.md").unwrap(),
            "runbooks/payments.md"
        );
        assert_eq!(normalize_path("./MOLE.md").unwrap(), "MOLE.md");
        assert_eq!(normalize_path("a\\b.md").unwrap(), "a/b.md");
        assert!(normalize_path("../etc/passwd").is_err());
        assert!(normalize_path("runbooks/.secret").is_err());
        assert!(normalize_path(".git/config").is_err());
        assert!(normalize_path("a//b").is_err());
        assert!(normalize_path("  ").is_err());
    }

    #[test]
    fn content_and_quota_have_limits() {
        assert!(check_content("ok").is_ok());
        assert!(check_content("a\0b").is_err());
        assert!(check_content(&"x".repeat(MAX_FILE_BYTES + 1)).is_err());
        assert!(check_quota(MAX_FILES, MAX_TOTAL_BYTES).is_ok());
        assert!(check_quota(MAX_FILES + 1, 0).is_err());
        assert!(check_quota(1, MAX_TOTAL_BYTES + 1).is_err());
    }

    #[test]
    fn revision_actions_round_trip() {
        for action in [
            RevisionAction::Created,
            RevisionAction::Updated,
            RevisionAction::Deleted,
            RevisionAction::Renamed,
            RevisionAction::Restored,
        ] {
            assert_eq!(RevisionAction::parse(action.as_str()), Some(action));
        }

        assert_eq!(RevisionAction::parse("moved"), None);
    }
}
