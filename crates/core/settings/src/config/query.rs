// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! 查询与检索：`[querier]`、`[search]`（含 admission / streaming_agg_cache）、`[search_jobs]`。

use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuerierSettings {
    /// SQL 查询的 DataFusion 并行度，0 = 按 CPU 数。每次表扫描最多同时读这么多个文件。
    #[serde(default)]
    pub concurrency: u32,
    #[serde(default = "default_max_scan")]
    pub max_scan_rows: u64,
    /// planner 估算 rows 超过该阈值 → 强制转 async search-job。
    /// 0 表示禁用自动转 async。当前用「时间窗 + 单位窗口估算 rows」估计：
    /// `estimated_rows ≈ window_secs * default_throughput_per_sec`，
    /// 真实 DataFusion planner estimate 留 follow-up。
    #[serde(default = "default_auto_async_rows")]
    pub auto_async_threshold_rows: u64,
    /// 当前估算用：单位时间窗（秒）的平均行数；保守值。
    #[serde(default = "default_throughput")]
    pub estimate_throughput_per_sec: u64,
}

fn default_max_scan() -> u64 {
    100_000_000
}

fn default_auto_async_rows() -> u64 {
    50_000_000
}

fn default_throughput() -> u64 {
    1_000
}

impl Default for QuerierSettings {
    fn default() -> Self {
        Self {
            concurrency: 0,
            max_scan_rows: default_max_scan(),
            auto_async_threshold_rows: default_auto_async_rows(),
            estimate_throughput_per_sec: default_throughput(),
        }
    }
}

/// Search 差异化设置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchSettings {
    #[serde(default)]
    pub admission: AdmissionSettings,
    /// 结果行安全上限（ResultRowGuard AnalyzerRule）：无 LIMIT 且非聚合的查询注入此上限；
    /// 默认 100000，0 = 关闭。写了 LIMIT 的查询按它自己的 LIMIT。
    #[serde(default = "default_max_result_rows")]
    pub max_result_rows: usize,
    /// range PromQL 的按窗口分桶增量缓存（实时仪表盘刷新只重算活跃窗口）。
    #[serde(default)]
    pub stream_agg_cache: StreamAggCacheSettings,
    /// Memory, in MiB, that all running PromQL queries may hold in samples together. A query
    /// that finds it held by others waits briefly, then gets HTTP 429. 0 = a quarter of the
    /// node's memory limit.
    #[serde(default)]
    pub promql_memory_size: u64,
}

impl Default for SearchSettings {
    fn default() -> Self {
        Self {
            admission: AdmissionSettings::default(),
            max_result_rows: default_max_result_rows(),
            stream_agg_cache: StreamAggCacheSettings::default(),
            promql_memory_size: 0,
        }
    }
}

fn default_max_result_rows() -> usize {
    100_000
}

/// range PromQL 窗口聚合增量缓存设置。
///
/// 对 `rate(metric[range])` / `*_over_time` 等 range 查询，把按 step 网格归一后的
/// 已封存窗口桶（窗口右端 < 水位）缓存起来；仪表盘刷新（时间窗前移）时稳定桶直接
/// 命中缓存、仅活跃区扫描重算。`max_size = 0` 时整条路径短路，行为与未接缓存完全一致。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamAggCacheSettings {
    /// 缓存的内存上限，单位 MiB，按各条目缓存的 series 与桶估算；0 = 关闭。
    #[serde(default = "default_streaming_agg_max_size")]
    pub max_size: u64,
    /// 条目 TTL：兜底超出 `safe_lookback` 的乱序晚到导致的陈旧值。
    #[serde(
        default = "default_streaming_agg_ttl",
        with = "crate::config::duration"
    )]
    pub ttl: Duration,
    /// 安全回看窗口：仅缓存窗口右端早于 `now - safe_lookback` 的桶，把近段
    /// 全划为活跃（不缓存）以天然规避多数晚到数据。
    #[serde(
        default = "default_streaming_agg_safe_lookback",
        with = "crate::config::duration"
    )]
    pub safe_lookback: Duration,
    /// 单个查询指纹下缓存的 series 数上限（防高基数标签把单条目撑爆）；0 = 不限。
    #[serde(default = "default_streaming_agg_max_series")]
    pub max_series_per_query: usize,
}

fn default_streaming_agg_max_size() -> u64 {
    256
}

fn default_streaming_agg_ttl() -> Duration {
    Duration::from_secs(300)
}

fn default_streaming_agg_safe_lookback() -> Duration {
    Duration::from_secs(300)
}

fn default_streaming_agg_max_series() -> usize {
    10_000
}

impl Default for StreamAggCacheSettings {
    fn default() -> Self {
        Self {
            max_size: default_streaming_agg_max_size(),
            ttl: default_streaming_agg_ttl(),
            safe_lookback: default_streaming_agg_safe_lookback(),
            max_series_per_query: default_streaming_agg_max_series(),
        }
    }
}

/// Search admission（并发槽位准入）设置：每个工作组在本节点同时执行的查询数有上限，超出的按
/// 到达顺序排队。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdmissionSettings {
    /// 未在 `groups` 显式配置的工作组的**节点**并发上限；0 = 不限。默认 CPU 数的 2 倍。
    #[serde(default = "default_admission_max_concurrent")]
    pub default_max_concurrent: usize,
    /// 工作组名 → 节点并发上限。
    #[serde(default)]
    pub groups: std::collections::HashMap<String, usize>,
    /// 角色名（owner/admin/editor/viewer）→ 工作组名；缺省落 `default`。
    #[serde(default)]
    pub role_map: std::collections::HashMap<String, String>,
    /// 节点槽位满时查询排队最多等多久，等不到返回 429；"0s" = 满了立刻返回 429。
    #[serde(
        default = "default_admission_max_wait",
        with = "crate::config::duration"
    )]
    pub max_wait: Duration,
    /// 未在 `cluster_groups` 配置的工作组的**集群**（全节点合计）软上限；0 = 不限。
    #[serde(default)]
    pub cluster_default_max_concurrent: usize,
    /// 工作组名 → 集群软上限。
    #[serde(default)]
    pub cluster_groups: std::collections::HashMap<String, usize>,
    /// 跨节点负载发布 / 集群视图刷新间隔；"0s" = 用默认 5s。
    #[serde(default, with = "crate::config::duration")]
    pub cluster_sync_interval: Duration,
    /// 集群负载行新鲜度窗口；超此未更新的节点行不计入集群视图。"0s" = 默认 30s。
    #[serde(default, with = "crate::config::duration")]
    pub cluster_stale: Duration,
}

/// 一条查询自己就能用满全部 CPU（DataFusion 并行度默认按 CPU 数），同时执行再多只会互相拖慢。
/// 2 倍留出查询在等 I/O、做规划时的空当。
fn default_admission_max_concurrent() -> usize {
    std::thread::available_parallelism()
        .map_or(1, usize::from)
        .saturating_mul(2)
}

fn default_admission_max_wait() -> Duration {
    Duration::from_secs(60)
}

impl Default for AdmissionSettings {
    fn default() -> Self {
        Self {
            default_max_concurrent: default_admission_max_concurrent(),
            groups: Default::default(),
            role_map: Default::default(),
            max_wait: default_admission_max_wait(),
            cluster_default_max_concurrent: 0,
            cluster_groups: Default::default(),
            cluster_sync_interval: Duration::ZERO,
            cluster_stale: Duration::ZERO,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchJobsSettings {
    /// Maximum Search Jobs executing concurrently on one node. Claiming always uses one poller.
    #[serde(default = "default_search_workers")]
    pub workers: u32,
    /// Initial fallback poll delay; notification wakeups normally avoid waiting for this timeout.
    #[serde(default = "default_search_idle", with = "crate::config::duration")]
    pub idle_poll: Duration,
    #[serde(default = "default_search_cleanup", with = "crate::config::duration")]
    pub cleanup_interval: Duration,
}

fn default_search_workers() -> u32 {
    2
}

fn default_search_idle() -> Duration {
    Duration::from_secs(2)
}

fn default_search_cleanup() -> Duration {
    Duration::from_secs(3600)
}

impl Default for SearchJobsSettings {
    fn default() -> Self {
        Self {
            workers: default_search_workers(),
            idle_poll: default_search_idle(),
            cleanup_interval: default_search_cleanup(),
        }
    }
}
