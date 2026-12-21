// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! 本地、分布式与联邦查询运行时装配。

use std::sync::Arc;

use domain::query::{PromqlEngine, QueryEngine};
use postgres::repositories::cluster::events::{
    ClusterEventOutboxRepository, ClusterOrgLinkRepository, ClusterResourceVersionRepository,
    PgClusterEventOutboxRepository, PgClusterOrgLinkRepository, PgClusterResourceVersionRepository,
    PgSeenEventsRepository, SeenEventsRepository,
};
use settings::Settings;

use super::{core::Core, iam::IamRuntime, storage::StorageRuntime};
use crate::{
    api::state::LocalQueryEngines,
    app::query::QueryService,
    infra::{
        caching::QueryResultCache,
        cluster::{
            ClusterSecretRepository, PgClusterSecretRepository, PgRemoteClustersRepository,
            RemoteClustersRepository,
        },
        query::{
            batches::BatchQueryEngine,
            federated::FederatedDistributedEngine,
            language_router::LanguageRoutedEngine,
            parquet_table::parquet_metadata_cache,
            promql::{PromQLEngine, SampleBudget},
            remote::{RemotePromqlEngine, RemoteQueryClient, RemoteSqlEngine},
            tantivy_pruner::TantivyPruner,
        },
        search::{
            datafusion_engine::DataFusionEngine,
            tantivy_index::{IndexHandle, SearcherCache},
        },
    },
};

pub(super) struct QueryRuntime {
    pub(super) query: Arc<QueryService>,
    /// 告警评估器的查询入口：SQL 与 PromQL 规则各走自己的引擎。
    pub(super) alert_engine: Arc<dyn QueryEngine>,
    /// 本节点用本地数据执行查询的引擎；querier 角色经内部 gRPC 提供给其它节点。
    pub(super) local_engines: LocalQueryEngines,
    pub(super) remote_clusters: Arc<dyn RemoteClustersRepository>,
    pub(super) cluster_event_outbox: Arc<dyn ClusterEventOutboxRepository>,
    pub(super) cluster_resource_version: Arc<dyn ClusterResourceVersionRepository>,
    pub(super) cluster_org_link: Arc<dyn ClusterOrgLinkRepository>,
    pub(super) seen_events: Arc<dyn SeenEventsRepository>,
    pub(super) federation_cancel:
        Arc<crate::infra::query::federation_cancel::FederationCancelRegistry>,
    pub(super) cluster_secrets: Arc<dyn ClusterSecretRepository>,
}

impl QueryRuntime {
    pub(super) async fn build(settings: &Settings, core: &Core, storage: &StorageRuntime) -> Self {
        let read_store = core.object_reader.store();

        let index_handle_cache = Arc::new(crate::infra::caching::IndexHandleCache::<
            Arc<IndexHandle>,
        >::new(settings.cache.index_handle.clone()));

        let tantivy_result_cache = Arc::new(crate::infra::caching::TantivyResultCache::new(
            &settings.cache.tantivy_result,
        ));

        let tantivy_footer_cache = Arc::new(crate::infra::caching::TantivyFooterCache::new(
            &settings.cache.tantivy_footer,
        ));

        let tantivy_pruner = Arc::new(
            TantivyPruner::new(index_handle_cache, read_store.clone())
                .with_result_cache(tantivy_result_cache)
                .with_footer_cache(tantivy_footer_cache)
                .with_searcher_cache(SearcherCache::new(
                    settings.cache.tantivy_searcher.max_bytes(),
                )),
        );

        let log_patterns: Arc<dyn postgres::repositories::log_patterns::LogPatternRepository> =
            Arc::new(
                postgres::repositories::log_patterns::PgLogPatternRepository::new(
                    core.pool.clone(),
                ),
            );

        // Parsed Parquet footers, shared by the SQL and PromQL engines: both open the same
        // immutable objects.
        let metadata_cache = parquet_metadata_cache(settings.cache.parquet_metadata.max_bytes());

        let local_engine = Arc::new(
            DataFusionEngine::new(storage.catalog_files.clone(), read_store.clone())
                .with_tantivy_pruner(tantivy_pruner)
                .with_catalog_source(storage.catalog_query.clone())
                .with_streams(core.streams.clone())
                .with_log_patterns(log_patterns.clone())
                .with_regex_patterns(core.regex_patterns.clone())
                .with_max_result_rows(settings.search.max_result_rows)
                .with_max_scan_rows(settings.querier.max_scan_rows)
                .with_parallelism(settings.querier.concurrency as usize)
                .with_field_keys(core.field_key_service.clone())
                .with_parquet_metadata_cache(metadata_cache.clone()),
        );

        let local_promql: Arc<PromQLEngine> = {
            let budget = SampleBudget::sized(settings.search.promql_memory_size);

            tracing::info!(
                bytes = budget.bytes(),
                "PromQL queries share a memory budget for samples"
            );

            let engine = PromQLEngine::new(storage.catalog_files.clone(), read_store.clone())
                .with_streams(core.streams.clone())
                .with_metric_directory(core.metric_directory.clone())
                .with_catalog_source(storage.catalog_query.clone())
                .with_max_scan_rows(settings.querier.max_scan_rows)
                .with_sample_budget(budget)
                .with_parquet_metadata_cache(metadata_cache);

            let settings = &settings.search.stream_agg_cache;

            let engine = if settings.max_size > 0 {
                let cache = Arc::new(crate::infra::caching::StreamingAggCache::new(settings));

                engine.with_streaming_cache(
                    cache,
                    std::time::Duration::from_secs(settings.safe_lookback_secs),
                )
            } else {
                engine
            };

            Arc::new(engine)
        };

        let local_batches: Arc<dyn BatchQueryEngine> = local_engine.clone();
        let local_sql: Arc<dyn QueryEngine> = local_engine;

        let local_engines = LocalQueryEngines {
            sql: local_sql.clone(),
            promql: local_promql.clone(),
            batches: local_batches.clone(),
        };

        // querier 角色（含 standalone）用本节点的引擎；其余节点把 SQL 与 PromQL 查询交给
        // querier 节点执行，由它用本地引擎完整执行。
        let (sql_engine, promql_engine, batch_engine): (
            Arc<dyn QueryEngine>,
            Arc<dyn PromqlEngine>,
            Arc<dyn BatchQueryEngine>,
        ) = if core.roles.run_querier {
            (local_sql, local_promql, local_batches)
        } else {
            let client = RemoteQueryClient::new(
                core.registry.clone(),
                (settings.grpc.max_message_size as usize).saturating_mul(1024 * 1024),
            );
            let remote_sql = Arc::new(RemoteSqlEngine::new(client.clone()));

            (
                remote_sql.clone(),
                Arc::new(RemotePromqlEngine::new(client)),
                remote_sql,
            )
        };

        let alert_engine: Arc<dyn QueryEngine> = Arc::new(LanguageRoutedEngine::new(
            sql_engine.clone(),
            promql_engine.clone(),
        ));

        let remote_clusters: Arc<dyn RemoteClustersRepository> =
            Arc::new(PgRemoteClustersRepository::new(core.pool.clone()));
        let cluster_event_outbox: Arc<dyn ClusterEventOutboxRepository> =
            Arc::new(PgClusterEventOutboxRepository::new(core.pool.clone()));
        let cluster_resource_version: Arc<dyn ClusterResourceVersionRepository> =
            Arc::new(PgClusterResourceVersionRepository::new(core.pool.clone()));
        let cluster_org_link: Arc<dyn ClusterOrgLinkRepository> =
            Arc::new(PgClusterOrgLinkRepository::new(core.pool.clone()));
        let seen_events: Arc<dyn SeenEventsRepository> =
            Arc::new(PgSeenEventsRepository::new(core.pool.clone()));
        let federation_cancel =
            Arc::new(crate::infra::query::federation_cancel::FederationCancelRegistry::new());

        let cluster_secrets: Arc<dyn ClusterSecretRepository> = Arc::new(
            PgClusterSecretRepository::new(core.pool.clone(), core.cipher_root_key.clone()),
        );

        let federated_engine: Arc<dyn QueryEngine> = Arc::new(
            FederatedDistributedEngine::new(
                sql_engine.clone(),
                remote_clusters.clone(),
                storage.catalog_files.clone(),
                read_store.clone(),
            )
            .with_secrets(cluster_secrets.clone())
            .with_field_keys(core.field_key_service.clone())
            .with_regex_patterns(core.regex_patterns.clone())
            .with_log_patterns(log_patterns)
            .with_cancel_registry(federation_cancel.clone())
            .with_catalog_source(storage.catalog_query.clone())
            .with_streams(core.streams.clone()),
        );

        tracing::info!(
            default_max_concurrent = settings.search.admission.default_max_concurrent,
            max_wait_secs = settings.search.admission.max_wait_secs,
            "query admission configured"
        );

        let admission = Arc::new(crate::app::search::AdmissionController::new(
            crate::app::search::AdmissionConfig {
                default_max_concurrent: settings.search.admission.default_max_concurrent,
                groups: settings.search.admission.groups.clone(),
                role_map: settings.search.admission.role_map.clone(),
                max_wait: std::time::Duration::from_secs(settings.search.admission.max_wait_secs),
                cluster_default_max_concurrent: settings
                    .search
                    .admission
                    .cluster_default_max_concurrent,
                cluster_groups: settings.search.admission.cluster_groups.clone(),
            },
        ));

        let query_result_cache =
            Arc::new(QueryResultCache::new(settings.cache.query_result.clone()));
        let mut query_service = QueryService::new(federated_engine, promql_engine, admission)
            .with_field_masking(core.field_masking_service.clone())
            .with_batch_engine(batch_engine);

        if settings.cache.query_result.capacity > 0 {
            query_service = query_service.with_result_cache(query_result_cache);
        }

        let query = Arc::new(query_service);

        let cluster_admission_enabled = settings.search.admission.cluster_default_max_concurrent
            > 0
            || !settings.search.admission.cluster_groups.is_empty();

        let _admission_sync = (core.roles.run_querier && cluster_admission_enabled).then(|| {
            let repository: Arc<
                dyn postgres::repositories::search::admission_load::SearchAdmissionLoadRepository,
            > = Arc::new(
                postgres::repositories::search::admission_load::PgSearchAdmissionLoadRepository::new(
                    core.pool.clone(),
                ),
            );

            crate::bootstrap::workers::admission_load_sync::AdmissionLoadSync::new(
                core.node_id.clone(),
                query.admission(),
                repository,
                settings.search.admission.cluster_sync_interval_secs,
                settings.search.admission.cluster_stale_secs,
            )
            .spawn()
        });

        Self {
            query,
            alert_engine,
            local_engines,
            remote_clusters,
            cluster_event_outbox,
            cluster_resource_version,
            cluster_org_link,
            seen_events,
            federation_cancel,
            cluster_secrets,
        }
    }

    pub(super) fn spawn_federation_workers(
        &self,
        settings: &Settings,
        core: &Core,
        iam: &IamRuntime,
    ) {
        let _cluster_event_sync = core.roles.run_alert.then(|| {
            crate::bootstrap::workers::cluster::event_sync::ClusterEventSync::new(
                iam.instance_settings.clone(),
                self.remote_clusters.clone(),
                self.cluster_org_link.clone(),
                self.cluster_event_outbox.clone(),
                self.seen_events.clone(),
                self.cluster_secrets.clone(),
                (settings.grpc.max_message_size as usize).saturating_mul(1024 * 1024),
            )
            .with_ownership(core.alert_ownership.clone())
            .spawn()
        });

        let _cluster_gossip = core.roles.run_alert.then(|| {
            crate::bootstrap::workers::cluster::gossip::ClusterGossip::new(
                iam.instance_settings.clone(),
                self.remote_clusters.clone(),
                self.cluster_org_link.clone(),
                self.cluster_secrets.clone(),
            )
            .with_ownership(core.alert_ownership.clone())
            .spawn()
        });
    }
}
