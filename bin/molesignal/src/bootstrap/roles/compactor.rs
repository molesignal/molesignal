// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! compactor 角色：周期合并小 parquet + retention 扫描。
//!
//! - 每 `interval_secs` 一次完整扫描：遍历所有 org / stream，逐个 `sweep_one + retention_sweep`；
//!   指标流随后让指标目录忘掉保留期之前的部分。
//! - 两次完整扫描之间每 [`CHANGED_SWEEP_INTERVAL`] 合并一次最近的分区（`sweep_changed`）：只看
//!   上次扫描之后有新文件、或还有分区等着写完的数据集，写入停下后很快就合并成大文件，查询不用
//!   等下一次完整扫描。
//! - 多个 compactor 节点按数据流分担：每个数据流只由它的 owner 节点处理（见
//!   [`WorkOwnership`]），合并、降采样、retention 因此始终在同一个节点上依次执行。
//! - 并发上限 `max_concurrent_groups` 用 `tokio::sync::Semaphore` 控制（同一 tick 内
//!   并行处理多个 stream，单 stream 内部仍串行）。

use std::{sync::Arc, time::Duration};

use domain::{
    iam::{InstanceSettingsRepository, OrganizationRepository},
    metrics::MetricDirectory,
    stream::{Downsample, StreamRepository, StreamSettings, StreamType},
};
use kernel::{
    drain::DrainController,
    time::{TimeRange, TimestampMicros},
};
use object_store::{ObjectStore, ObjectStoreExt, path::Path as ObjPath};
use postgres::repositories::investigation_blobs::InvestigationBlobRepository;
use tokio::{
    sync::Semaphore,
    task::JoinHandle,
    time::{Instant, MissedTickBehavior},
};

use crate::{app::cluster::WorkOwnership, infra::storage::compactor::Compactor};

/// 投资栈 ephemeral payload 保留 7 天（web-investigation-shell）。
const INVESTIGATION_BLOB_TTL_SECS: i64 = 7 * 86_400;

/// 归属指标里这项工作的名字。
const WORK: &str = "compaction";

/// 两次完整扫描之间合并最近分区的间隔。数据集没有变化时这一轮只读一次它的版本号。
const CHANGED_SWEEP_INTERVAL: Duration = Duration::from_secs(30);

/// 一轮处理哪些事。
#[derive(Clone, Copy)]
enum Pass {
    /// 合并全部保留期内的小文件、按天合并、降采样和 retention；`default_retention_days` 是数据流
    /// 没有设置保留天数时保留的天数。
    Full { default_retention_days: u32 },
    /// 只合并有变化的数据集最近的分区。
    Changed,
}

/// 启动后台 compactor tick 任务。
///
/// 返回 `JoinHandle` 由调用方持有（standalone 模式下 bootstrap 阶段 spawn 即可）。
#[allow(clippy::too_many_arguments)]
pub fn spawn_compactor_loop(
    compactor: Arc<Compactor>,
    orgs: Arc<dyn OrganizationRepository>,
    streams: Arc<dyn StreamRepository>,
    metric_directory: Arc<dyn MetricDirectory>,
    instance_settings: Arc<dyn InstanceSettingsRepository>,
    ownership: Arc<WorkOwnership>,
    investigation_blobs: Arc<dyn InvestigationBlobRepository>,
    object_store: Arc<dyn ObjectStore>,
    drain: Arc<DrainController>,
) -> JoinHandle<()> {
    let settings = compactor.settings();
    let max = settings.max_concurrent_groups.max(1) as usize;
    let sem = Arc::new(Semaphore::new(max));
    let interval = settings.interval.max(Duration::from_secs(1));

    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval.min(CHANGED_SWEEP_INTERVAL));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

        // 第一次 tick 立刻触发；启动时先不扫，避免与 intake replay 抢资源。
        ticker.tick().await;
        let mut blob_sweep_at = TimestampMicros::now().0;
        let mut full_at = Instant::now() + interval;

        loop {
            ticker.tick().await;

            // 节点退役：停接新活——结束 compaction loop（合并/降采样可中断，下次启动续做）。
            if drain.is_draining() {
                tracing::info!("compactor draining; stopping compaction loop");
                break;
            }

            if Instant::now() < full_at {
                let changed = run_once(
                    &compactor,
                    orgs.as_ref(),
                    streams.as_ref(),
                    &metric_directory,
                    &ownership,
                    &sem,
                    Pass::Changed,
                )
                .await;

                if let Err(error) = changed {
                    tracing::warn!(%error, "compactor sweep of changed datasets failed");
                }

                continue;
            }

            full_at = Instant::now() + interval;

            // 数据流没有设置保留天数时用平台设置里的天数。读不出时这一轮不做：按猜的天数删数据
            // 收不回来。
            let default_retention_days = match instance_settings.get().await {
                Ok(settings) => settings.default_retention_days,
                Err(error) => {
                    tracing::warn!(%error, "instance settings unreadable; compactor tick skipped");
                    continue;
                }
            };

            match run_once(
                &compactor,
                orgs.as_ref(),
                streams.as_ref(),
                &metric_directory,
                &ownership,
                &sem,
                Pass::Full {
                    default_retention_days,
                },
            )
            .await
            {
                Ok(owned) => ownership.record_owned(WORK, owned),
                Err(e) => tracing::warn!(error = %e, "compactor tick failed"),
            }

            // 投资栈 blob retention 一天一次即可
            let now = TimestampMicros::now().0;

            if now - blob_sweep_at >= 86_400 * 1_000_000 {
                blob_sweep_at = now;
                let cutoff = now - INVESTIGATION_BLOB_TTL_SECS * 1_000_000;

                match investigation_blobs.delete_older_than(cutoff).await {
                    Ok(keys) if !keys.is_empty() => {
                        tracing::info!(rows = keys.len(), "swept investigation blobs");

                        // 顺带清掉对象存储里对应的 blob 对象，避免孤儿（best-effort）。
                        for key in keys {
                            if let Ok(path) = ObjPath::parse(&key) {
                                let _ = object_store.delete(&path).await;
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(e) => tracing::warn!(error = %e, "investigation_blobs sweep failed"),
                }
            }
        }
    })
}

/// 对本节点拥有的全部数据流做一轮 `pass`，返回其数量。
async fn run_once(
    compactor: &Arc<Compactor>,
    orgs: &dyn OrganizationRepository,
    streams: &dyn StreamRepository,
    metric_directory: &Arc<dyn MetricDirectory>,
    ownership: &WorkOwnership,
    sem: &Arc<Semaphore>,
    pass: Pass,
) -> anyhow::Result<usize> {
    let org_list = orgs.list().await?;
    let now = TimestampMicros::now();
    let mut handles = Vec::new();

    for org in org_list {
        let stream_list = streams.list(&org.id).await?;

        for stream in stream_list {
            let permit = sem.clone().acquire_owned().await?;

            // 拿到并发名额后再判定归属：排在前面的数据流可能跑了很久，成员视图已经变了。
            if !ownership.owns(stream.id.as_str()).await {
                continue;
            }

            // 合并后的文件怎么写、按天合并与降采样都是数据流自己的设置；读不出时这一轮不按天合并、
            // 不降采样，合并后的文件按默认设置写。
            let settings = match streams.get_settings(&stream.id).await {
                Ok(settings) => settings,
                Err(error) => {
                    tracing::warn!(stream = %stream.name, %error, "stream settings unreadable");

                    StreamSettings {
                        daily_merge: false,
                        downsample: Downsample::default(),
                        ..StreamSettings::default()
                    }
                }
            };

            let Pass::Full {
                default_retention_days,
            } = pass
            else {
                let compactor = compactor.clone();

                handles.push(tokio::spawn(async move {
                    let _permit = permit;

                    if let Err(error) = compactor.sweep_changed(&stream, &settings).await {
                        tracing::warn!(stream = %stream.name, %error, "sweep_changed failed");
                    }
                }));

                continue;
            };

            let compactor = compactor.clone();
            let metric_directory = metric_directory.clone();
            let stream = stream.clone();

            let h = tokio::spawn(async move {
                let _permit = permit;
                let retention_days = stream.effective_retention_days(default_retention_days);

                let lookback =
                    TimestampMicros(now.0.saturating_sub(
                        i64::from(retention_days).saturating_mul(86_400 * 1_000_000),
                    ));

                if let Err(e) = compactor
                    .sweep_one(&stream, TimeRange::new(lookback, now), &settings)
                    .await
                {
                    tracing::warn!(stream = %stream.name, error = %e, "sweep_one failed");
                }

                // 降采样：把早于阈值的 metrics 预聚合成时间桶（关闭时 no-op）。
                if let Err(e) = compactor
                    .downsample_sweep(&stream, settings.downsample)
                    .await
                {
                    tracing::warn!(stream = %stream.name, error = %e, "downsample_sweep failed");
                }

                // Retention runs after derivation so an aggressive cutoff cannot remove raw
                // inputs before an enabled raw-to-rollup transform has a chance to publish.
                if let Err(e) = compactor
                    .retention_sweep(&stream, default_retention_days)
                    .await
                {
                    tracing::warn!(stream = %stream.name, error = %e, "retention_sweep failed");
                }

                // 指标目录跟着保留期走：截止时间之前就再没出现的指标不再列出。
                if stream.stream_type == StreamType::METRICS
                    && let Err(e) = metric_directory.forget_before(&stream, lookback).await
                {
                    tracing::warn!(
                        stream = %stream.name,
                        error = %e,
                        "metric directory retention failed"
                    );
                }
            });

            handles.push(h);
        }
    }

    let owned = handles.len();

    for h in handles {
        let _ = h.await;
    }

    Ok(owned)
}

#[cfg(test)]
mod tests {
    use domain::{cluster::PeerRole, metrics::MemoryMetricDirectory};
    use object_store::memory::InMemory;
    use settings::{CompactorSettings, ObjectCacheSettings};

    use super::*;
    use crate::{
        app::cluster::ownership::test_support::Nodes,
        bootstrap::test_support::tenants,
        infra::{
            intake::dataset_resolver::test_support::StubFileCatalog,
            storage::{
                manifest::PartitionManifestReader, object_reader::ObjectReader,
                parquet::writer::ParquetWriter,
            },
        },
    };

    fn compactor() -> Arc<Compactor> {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let object_reader =
            ObjectReader::build(store.clone(), "local", &ObjectCacheSettings::default()).unwrap();
        Arc::new(Compactor::new(
            Arc::new(StubFileCatalog::default()),
            object_reader.clone(),
            Arc::new(PartitionManifestReader::new(object_reader, 8 * 1024 * 1024)),
            Arc::new(ParquetWriter::new(store.clone())),
            store,
            CompactorSettings::default(),
            std::time::Duration::from_secs(3600),
        ))
    }

    async fn swept_by(nodes: &Arc<Nodes>, node_id: &str) -> usize {
        let (orgs, streams) = tenants(4, 10);
        let ownership =
            WorkOwnership::new(nodes.clone(), node_id, PeerRole::Compactor, Duration::ZERO);
        run_once(
            &compactor(),
            &orgs,
            &streams,
            &(Arc::new(MemoryMetricDirectory::default()) as Arc<dyn MetricDirectory>),
            &ownership,
            &Arc::new(Semaphore::new(4)),
            Pass::Full {
                default_retention_days: 30,
            },
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_lone_compactor_sweeps_every_stream() {
        let nodes = Nodes::of(&[("compactor-0", PeerRole::Compactor)]);
        assert_eq!(swept_by(&nodes, "compactor-0").await, 40);
        // 不在成员视图里的节点已被接管，不再处理任何数据流。
        assert_eq!(swept_by(&nodes, "compactor-1").await, 0);
    }

    #[tokio::test]
    async fn compactors_split_the_streams_between_them() {
        let nodes = Nodes::of(&[
            ("compactor-0", PeerRole::Compactor),
            ("compactor-1", PeerRole::Compactor),
        ]);
        let first = swept_by(&nodes, "compactor-0").await;
        let second = swept_by(&nodes, "compactor-1").await;
        assert!(first > 0 && second > 0, "{first} + {second}");
        assert_eq!(first + second, 40);
    }
}
