// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! `[cache]` —— 进程内缓存与远端 ObjectStore 的本地 range-block 缓存。

use std::{path::PathBuf, time::Duration};

use serde::{Deserialize, Serialize};

const MIB: u64 = 1024 * 1024;

/// 单层缓存容量与 TTL。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheLayerSettings {
    pub capacity: u64,
    #[serde(with = "crate::config::duration")]
    pub ttl: Duration,
}

impl CacheLayerSettings {
    pub const fn new(capacity: u64, ttl: Duration) -> Self {
        Self { capacity, ttl }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheSettings {
    /// Immutable Index Artifact key → opened index handle.
    #[serde(default = "default_index_handle_cache")]
    pub index_handle: CacheLayerSettings,
    /// `blake3(stmt + org + time_range + role)` → `QueryResult`
    #[serde(default = "default_query_result_cache")]
    pub query_result: CacheLayerSettings,
    /// 远端 ObjectStore 的本地 range-block 缓存。LocalFileSystem 自动旁路。
    #[serde(default)]
    pub object: ObjectCacheSettings,
    /// `(index_object_key, field, term)` → `count: u64`，命中跳过 `IndexHandle::count_term`。
    /// `capacity = 0` 整层关闭，行为退化为无 cache。
    #[serde(default)]
    pub tantivy_result: TantivyResultCacheSettings,
    /// `index_object_key` → `Arc<TantivyFooter>` 缓存 tantivy 归档 bytes + 解析后的 schema，
    /// IndexHandle 过期后短路掉对象存储 GET。`capacity = 0` 整层关闭。
    #[serde(default)]
    pub tantivy_footer: TantivyFooterCacheSettings,
    /// Index Artifact object key → its open searcher, with the term dictionaries it has read.
    #[serde(default)]
    pub tantivy_searcher: TantivySearcherCacheSettings,
    /// Primary Artifact object key → 解析后的 Parquet footer（含 page index）。
    #[serde(default)]
    pub parquet_metadata: ParquetMetadataCacheSettings,
}

fn default_index_handle_cache() -> CacheLayerSettings {
    CacheLayerSettings::new(10_000, Duration::from_secs(600))
}

fn default_query_result_cache() -> CacheLayerSettings {
    CacheLayerSettings::new(1_000, Duration::from_secs(60))
}

impl Default for CacheSettings {
    fn default() -> Self {
        Self {
            index_handle: default_index_handle_cache(),
            query_result: default_query_result_cache(),
            object: ObjectCacheSettings::default(),
            tantivy_result: TantivyResultCacheSettings::default(),
            tantivy_footer: TantivyFooterCacheSettings::default(),
            tantivy_searcher: TantivySearcherCacheSettings::default(),
            parquet_metadata: ParquetMetadataCacheSettings::default(),
        }
    }
}

/// `[cache.parquet_metadata]` —— 查询打开 Parquet 文件时解析出的 footer（含 page index）。
///
/// Key = immutable Primary Artifact object key。命中时打开文件不再读 footer；`max_size = 0`
/// 整层关闭。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParquetMetadataCacheSettings {
    /// 缓存的最大大小，单位 MiB。
    #[serde(default = "default_parquet_metadata_max_size")]
    pub max_size: u64,
}

fn default_parquet_metadata_max_size() -> u64 {
    256
}

impl Default for ParquetMetadataCacheSettings {
    fn default() -> Self {
        Self {
            max_size: default_parquet_metadata_max_size(),
        }
    }
}

impl ParquetMetadataCacheSettings {
    pub fn max_bytes(&self) -> u64 {
        self.max_size.saturating_mul(MIB)
    }
}

/// `[cache.tantivy_searcher]`: index archives kept open for the next query.
///
/// Looking up an ID opens every archive and reads its field's dictionary whole. An open archive
/// counts with the dictionaries read from it. `max_size = 0` turns it off.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TantivySearcherCacheSettings {
    /// Most memory the cache takes, in MiB.
    #[serde(default = "default_tantivy_searcher_max_size")]
    pub max_size: u64,
}

fn default_tantivy_searcher_max_size() -> u64 {
    128
}

impl Default for TantivySearcherCacheSettings {
    fn default() -> Self {
        Self {
            max_size: default_tantivy_searcher_max_size(),
        }
    }
}

impl TantivySearcherCacheSettings {
    pub fn max_bytes(&self) -> u64 {
        self.max_size.saturating_mul(MIB)
    }
}

/// `[cache.tantivy_result]` —— tantivy 谓词结果 cache。
///
/// Key = `(index_object_key, field, term)`、Value = `count: u64`。`capacity = 0`
/// 视为整层关闭：`TantivyPruner::prune` 不查 cache、不写 cache，直接走 tantivy。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TantivyResultCacheSettings {
    #[serde(default = "default_tantivy_result_capacity")]
    pub capacity: u64,
    #[serde(
        default = "default_tantivy_result_ttl",
        with = "crate::config::duration"
    )]
    pub ttl: Duration,
}

fn default_tantivy_result_capacity() -> u64 {
    1_000_000
}

fn default_tantivy_result_ttl() -> Duration {
    Duration::from_secs(600)
}

impl Default for TantivyResultCacheSettings {
    fn default() -> Self {
        Self {
            capacity: default_tantivy_result_capacity(),
            ttl: default_tantivy_result_ttl(),
        }
    }
}

/// `[cache.tantivy_footer]` —— tantivy 归档 footer cache。
///
/// Key = immutable Index Artifact object key、Value = lightweight parsed footer metadata.
/// `capacity = 0` 视为整层关闭：archive 重新打开时重新执行 range reads。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TantivyFooterCacheSettings {
    #[serde(default = "default_tantivy_footer_capacity")]
    pub capacity: u64,
    #[serde(
        default = "default_tantivy_footer_ttl",
        with = "crate::config::duration"
    )]
    pub ttl: Duration,
}

fn default_tantivy_footer_capacity() -> u64 {
    // Footer values contain Puffin metadata, footer payload and schema only (roughly a few KB),
    // not complete archive bytes.
    100_000
}

fn default_tantivy_footer_ttl() -> Duration {
    Duration::from_secs(3600)
}

impl Default for TantivyFooterCacheSettings {
    fn default() -> Self {
        Self {
            capacity: default_tantivy_footer_capacity(),
            ttl: default_tantivy_footer_ttl(),
        }
    }
}

/// `[cache.object]` —— 所有远端 Artifact/Manifest 共享的本地 block cache。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObjectCacheSettings {
    #[serde(default = "default_object_cache_enabled")]
    pub enabled: bool,
    #[serde(default = "default_object_cache_root")]
    pub root: PathBuf,
    /// 磁盘缓存的大小上限，单位 MiB。
    #[serde(default = "default_object_cache_max_size")]
    pub max_size: u64,
    /// block 大小，单位 MiB，范围 1–16。
    #[serde(default = "default_object_cache_block_size")]
    pub block_size: u64,
    /// 解码并校验过的 block 在内存里保留的大小，单位 MiB；同一 block 的后续读不再读盘、
    /// 不再校验。`0` 只用磁盘。
    #[serde(default = "default_object_cache_memory_size")]
    pub memory_size: u64,
    /// 需要保留的磁盘剩余空间，单位 MiB。
    #[serde(default = "default_object_cache_min_free_size")]
    pub min_free_size: u64,
    #[serde(default = "default_object_cache_max_concurrent_fetches")]
    pub max_concurrent_fetches: usize,
    #[serde(default = "default_object_cache_max_concurrent_fetches_per_object")]
    pub max_concurrent_fetches_per_object: usize,
}

fn default_object_cache_enabled() -> bool {
    true
}

fn default_object_cache_root() -> PathBuf {
    PathBuf::from("./data/cache/objects")
}

fn default_object_cache_max_size() -> u64 {
    10 * 1024
}

fn default_object_cache_block_size() -> u64 {
    4
}

fn default_object_cache_memory_size() -> u64 {
    256
}

fn default_object_cache_min_free_size() -> u64 {
    1024
}

fn default_object_cache_max_concurrent_fetches() -> usize {
    16
}

fn default_object_cache_max_concurrent_fetches_per_object() -> usize {
    4
}

impl Default for ObjectCacheSettings {
    fn default() -> Self {
        Self {
            enabled: default_object_cache_enabled(),
            root: default_object_cache_root(),
            max_size: default_object_cache_max_size(),
            block_size: default_object_cache_block_size(),
            memory_size: default_object_cache_memory_size(),
            min_free_size: default_object_cache_min_free_size(),
            max_concurrent_fetches: default_object_cache_max_concurrent_fetches(),
            max_concurrent_fetches_per_object:
                default_object_cache_max_concurrent_fetches_per_object(),
        }
    }
}

impl ObjectCacheSettings {
    pub fn is_effectively_enabled(&self) -> bool {
        self.enabled && self.max_size > 0
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_size.saturating_mul(MIB)
    }

    pub fn block_bytes(&self) -> u64 {
        self.block_size.saturating_mul(MIB)
    }

    pub fn memory_bytes(&self) -> u64 {
        self.memory_size.saturating_mul(MIB)
    }

    pub fn min_free_bytes(&self) -> u64 {
        self.min_free_size.saturating_mul(MIB)
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if !(1..=16).contains(&self.block_size) {
            anyhow::bail!("cache.object.block_size must be between 1 and 16 (MiB)");
        }

        if self.max_concurrent_fetches == 0 {
            anyhow::bail!("cache.object.max_concurrent_fetches must be greater than zero");
        }

        if self.max_concurrent_fetches_per_object == 0 {
            anyhow::bail!(
                "cache.object.max_concurrent_fetches_per_object must be greater than zero"
            );
        }

        Ok(())
    }
}
