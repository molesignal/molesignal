// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! `[storage]` Catalog lifecycle, index, GC, and reconciliation settings.

use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StorageSettings {
    #[serde(default)]
    pub catalog: CatalogSettings,
    #[serde(default)]
    pub index: IndexMaintenanceSettings,
    #[serde(default)]
    pub gc: GarbageCollectionSettings,
    #[serde(default)]
    pub reconciler: ReconcilerSettings,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogSettings {
    /// Seal partitions whose end is older than this, taking only the segments written
    /// at least that long ago, so data that arrives late is compacted first as well. Zero disables
    /// sealing. A sealed partition gets its manifest and the Bloom filters of its exact fields, and
    /// its sealed segments are no longer compacted: two days leave time for the hours to be merged
    /// into their day.
    #[serde(default = "default_seal_after", with = "crate::config::duration")]
    pub seal_after: Duration,
    /// 清单缓存的内存大小，单位 MiB。
    #[serde(default = "default_manifest_cache_size")]
    pub manifest_cache_size: u64,
    #[serde(default = "default_catalog_interval", with = "crate::config::duration")]
    pub interval: Duration,
    #[serde(default = "default_catalog_batch_size")]
    pub batch_size: u32,
}

fn default_seal_after() -> Duration {
    Duration::from_secs(48 * 3600)
}

fn default_manifest_cache_size() -> u64 {
    256
}

fn default_catalog_interval() -> Duration {
    Duration::from_secs(300)
}

fn default_catalog_batch_size() -> u32 {
    64
}

impl Default for CatalogSettings {
    fn default() -> Self {
        Self {
            seal_after: default_seal_after(),
            manifest_cache_size: default_manifest_cache_size(),
            interval: default_catalog_interval(),
            batch_size: default_catalog_batch_size(),
        }
    }
}

impl CatalogSettings {
    pub fn manifest_cache_bytes(&self) -> u64 {
        self.manifest_cache_size.saturating_mul(1024 * 1024)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexMaintenanceSettings {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_index_interval", with = "crate::config::duration")]
    pub interval: Duration,
    #[serde(default = "default_index_batch_size")]
    pub batch_size: u32,
    #[serde(default = "default_index_concurrency")]
    pub max_concurrency: usize,
    #[serde(
        default = "default_index_retry_after",
        with = "crate::config::duration"
    )]
    pub retry_after: Duration,
}

fn default_index_interval() -> Duration {
    Duration::from_secs(30)
}

fn default_index_batch_size() -> u32 {
    64
}

fn default_index_concurrency() -> usize {
    2
}

fn default_index_retry_after() -> Duration {
    Duration::from_secs(300)
}

impl Default for IndexMaintenanceSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            interval: default_index_interval(),
            batch_size: default_index_batch_size(),
            max_concurrency: default_index_concurrency(),
            retry_after: default_index_retry_after(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GarbageCollectionSettings {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_gc_interval", with = "crate::config::duration")]
    pub interval: Duration,
    #[serde(default = "default_gc_grace_period", with = "crate::config::duration")]
    pub grace_period: Duration,
    #[serde(default = "default_gc_lease", with = "crate::config::duration")]
    pub lease: Duration,
    #[serde(default = "default_gc_batch_size")]
    pub batch_size: u32,
    #[serde(default = "default_gc_concurrency")]
    pub max_concurrency: usize,
}

fn default_gc_interval() -> Duration {
    Duration::from_secs(30)
}

fn default_gc_grace_period() -> Duration {
    Duration::from_secs(3600)
}

fn default_gc_lease() -> Duration {
    Duration::from_secs(900)
}

fn default_gc_batch_size() -> u32 {
    128
}

fn default_gc_concurrency() -> usize {
    4
}

impl Default for GarbageCollectionSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            interval: default_gc_interval(),
            grace_period: default_gc_grace_period(),
            lease: default_gc_lease(),
            batch_size: default_gc_batch_size(),
            max_concurrency: default_gc_concurrency(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReconcilerSettings {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(
        default = "default_reconciler_interval",
        with = "crate::config::duration"
    )]
    pub interval: Duration,
    #[serde(default = "default_reconciler_batch_size")]
    pub batch_size: u32,
    #[serde(
        default = "default_reconciler_orphan_grace",
        with = "crate::config::duration"
    )]
    pub orphan_grace: Duration,
    #[serde(default = "default_reconciler_verify_checksums")]
    pub verify_checksums: bool,
}

fn default_true() -> bool {
    true
}

fn default_reconciler_interval() -> Duration {
    Duration::from_secs(300)
}

fn default_reconciler_batch_size() -> u32 {
    256
}

fn default_reconciler_orphan_grace() -> Duration {
    Duration::from_secs(24 * 3600)
}

fn default_reconciler_verify_checksums() -> bool {
    true
}

impl Default for ReconcilerSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            interval: default_reconciler_interval(),
            batch_size: default_reconciler_batch_size(),
            orphan_grace: default_reconciler_orphan_grace(),
            verify_checksums: default_reconciler_verify_checksums(),
        }
    }
}
