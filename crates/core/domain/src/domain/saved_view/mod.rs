// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Saved view bounded context：保存的 SQL/PromQL 查询。

use async_trait::async_trait;
use kernel::{Result, ids::Id, time::TimestampMicros};
use serde::{Deserialize, Serialize};

use crate::domain::query::QueryLanguage;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedView {
    pub id: Id,
    pub org_id: Id,
    pub owner_user_id: Id,
    pub name: String,
    pub language: QueryLanguage,
    pub statement: String,
    /// 回看时长（微秒）。
    pub time_range: i64,
    pub stream: Option<String>,
    pub tags: Vec<String>,
    pub pinned: bool,
    pub created_at: TimestampMicros,
    pub updated_at: TimestampMicros,
}

#[async_trait]
pub trait SavedViewRepository: Send + Sync {
    async fn create(&self, v: SavedView) -> Result<SavedView>;
    async fn update(&self, v: SavedView) -> Result<SavedView>;
    async fn get_by_id(&self, id: &Id) -> Result<SavedView>;
    async fn get(&self, org_id: &Id, id: &Id) -> Result<SavedView>;
    async fn list(&self, org_id: &Id, pinned_only: bool) -> Result<Vec<SavedView>>;
    async fn delete(&self, org_id: &Id, id: &Id) -> Result<()>;
}
