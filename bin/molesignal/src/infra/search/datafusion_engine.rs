// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! DataFusion-backed SQL `QueryEngine`。
//!
//! 当前实现把 Catalog/Buffer 快照裁剪后的对象与内存批次统一交给 DataFusion：
//!
//! 1. 解析 `QueryRequest` 拿到目标 stream（由 `StreamHint` 强制提供）；
//! 2. 先取 Buffer Snapshot，再取多 Dataset FileCatalog Snapshot，并按 checkpoint 去重；
//! 3. 注册显式候选文件的 [`PrunedParquetTable`]；
//! 4. projection / filter / limit 由 DataFusion 下推到 parquet 扫描；
//! 5. 仅最终结果物化为 `QueryResult`。

use std::{collections::HashMap, sync::Arc};

use async_trait::async_trait;
use datafusion::{common::TableReference, datasource::MemTable};
use domain::{
    masking::Masker,
    query::{QueryEngine, QueryRequest, QueryResult, StreamHint},
    storage::{DatasetTypeId, QueryFileSource},
    stream::{StreamRepository, StreamType as StreamTypeEnum},
};
use kernel::{Error, Result, ids::Id};
use object_store::ObjectStore;
use postgres::repositories::{
    log_patterns::LogPatternRepository, regex_patterns::RegexPatternRepository,
};
use query_language::{extract_referenced_tables, parse_sample_hint};

use crate::infra::{
    query::{
        batches::{BatchQueryEngine, QueryBatches},
        catalog_source::CatalogQuerySource,
        current_views,
        parquet_table::ParquetMetadataCache,
        planner::ensure_stream_in_org,
        tantivy_pruner::{TantivyPruner, rewrite_match_calls},
        udfs::{build_extract_pattern_udf, build_mask_udf, compile_patterns},
    },
    storage::minute_counts::{MinuteCountsCache, MinuteCountsKeys},
};

#[cfg(test)]
mod block_filter_tests;
mod blooms;
#[cfg(test)]
mod clustering_tests;
mod counts;
#[cfg(test)]
mod current_view_tests;
mod dataset;
mod execute;
mod functions;
mod located;
#[cfg(test)]
mod minute_count_tests;
mod newest;
mod paging;
#[cfg(test)]
mod range_count_tests;
mod selection;
mod shards;
#[cfg(test)]
mod span_count_tests;
mod tables;
#[cfg(test)]
mod time_window_tests;
mod waves;
#[cfg(test)]
mod widened_column_tests;

pub struct DataFusionEngine {
    files: Arc<dyn QueryFileSource>,
    object_store: Arc<dyn ObjectStore>,
    tantivy_pruner: Option<Arc<TantivyPruner>>,
    streams: Option<Arc<dyn StreamRepository>>,
    /// 可选 log_patterns repo；非空时 SQL 可用 `extract_pattern(message)`。
    log_patterns: Option<Arc<dyn LogPatternRepository>>,
    /// 可选 regex_patterns repo；非空时 SQL 含 `mask(col)` 按 org 加载脱敏规则注册 UDF。
    regex_patterns: Option<Arc<dyn RegexPatternRepository>>,
    /// 结果行安全上限（`ResultRowGuard` AnalyzerRule）；0 = 关闭。
    max_result_rows: usize,
    /// 单查询读取行数上限（`[querier].max_scan_rows`）；0 = 不限制。
    max_scan_rows: u64,
    /// DataFusion 的并行度（`[querier].concurrency`）；0 按 CPU 数。每次表扫描最多同时读这么多个
    /// 文件。
    parallelism: usize,
    /// 字段加密 DEK 服务；非空时 SQL 可用 `decrypt(col)`（执行期按 org 预载 DEK 还原密文）。
    field_keys: Option<Arc<postgres::cipher::FieldKeyService>>,
    /// FileCatalog + local buffer snapshot source. `None` preserves isolated unit-test fixtures.
    catalog_source: Option<Arc<CatalogQuerySource>>,
    /// Explicit Artifact relationships for isolated callers that do not own a FileCatalog.
    /// Production bootstrap leaves this empty because Catalog snapshots provide the mapping.
    explicit_tantivy_indexes: HashMap<String, String>,
    /// Segment id → where its minute counts are kept, for the same isolated callers.
    explicit_minute_count_keys: HashMap<String, MinuteCountsKeys>,
    /// Parsed Parquet footers shared by every query of this engine (`[cache.parquet_metadata]`).
    parquet_metadata: Option<ParquetMetadataCache>,
    /// Segments' minute counts read back for counts, shared by every query of this engine.
    minute_counts: MinuteCountsCache,
}

impl DataFusionEngine {
    pub fn new(files: Arc<dyn QueryFileSource>, object_store: Arc<dyn ObjectStore>) -> Self {
        Self {
            files,
            object_store,
            tantivy_pruner: None,
            streams: None,
            log_patterns: None,
            regex_patterns: None,
            max_result_rows: 0,
            max_scan_rows: 0,
            parallelism: 0,
            field_keys: None,
            catalog_source: None,
            explicit_tantivy_indexes: HashMap::new(),
            explicit_minute_count_keys: HashMap::new(),
            parquet_metadata: None,
            minute_counts: MinuteCountsCache::default(),
        }
    }

    /// 结果行安全上限（`ResultRowGuard`）；0 = 关闭。
    pub fn with_max_result_rows(mut self, max_rows: usize) -> Self {
        self.max_result_rows = max_rows;
        self
    }

    /// 单查询读取行数上限（`[querier].max_scan_rows`）；0 = 不限制。
    pub fn with_max_scan_rows(mut self, max_rows: u64) -> Self {
        self.max_scan_rows = max_rows;
        self
    }

    pub fn max_scan_rows(&self) -> u64 {
        self.max_scan_rows
    }

    /// DataFusion 的并行度（`[querier].concurrency`）；0 按 CPU 数。
    pub fn with_parallelism(mut self, parallelism: usize) -> Self {
        self.parallelism = parallelism;
        self
    }

    pub fn with_tantivy_pruner(mut self, pruner: Arc<TantivyPruner>) -> Self {
        self.tantivy_pruner = Some(pruner);
        self
    }

    /// 注入 StreamRepository → execute 前会调 [`ensure_stream_in_org`] 校验 streamHint
    /// 在当前 org 下存在。
    pub fn with_streams(mut self, streams: Arc<dyn StreamRepository>) -> Self {
        self.streams = Some(streams);
        self
    }

    pub fn with_log_patterns(mut self, patterns: Arc<dyn LogPatternRepository>) -> Self {
        self.log_patterns = Some(patterns);
        self
    }

    /// 注入 regex_patterns repo；非空时 SQL `mask(col)` 可用（按 org 加载脱敏规则）。
    pub fn with_regex_patterns(mut self, patterns: Arc<dyn RegexPatternRepository>) -> Self {
        self.regex_patterns = Some(patterns);
        self
    }

    /// 注入字段加密 DEK 服务；非空时 SQL `decrypt(col)` 可用。
    pub fn with_field_keys(mut self, svc: Arc<postgres::cipher::FieldKeyService>) -> Self {
        self.field_keys = Some(svc);
        self
    }

    pub fn with_catalog_source(mut self, source: Arc<CatalogQuerySource>) -> Self {
        self.catalog_source = Some(source);
        self
    }

    pub fn with_tantivy_index_keys(mut self, keys: HashMap<String, String>) -> Self {
        self.explicit_tantivy_indexes = keys;
        self
    }

    /// Segment id → the object of the segment's minute counts.
    pub fn with_minute_count_keys(mut self, keys: HashMap<String, String>) -> Self {
        self.explicit_minute_count_keys = keys
            .into_iter()
            .map(|(segment, key)| (segment, MinuteCountsKeys::own(key)))
            .collect();

        self
    }

    pub fn with_parquet_metadata_cache(mut self, cache: Option<ParquetMetadataCache>) -> Self {
        self.parquet_metadata = cache;
        self
    }

    /// 暴露 DEK 服务给包装层（distributed coordinator 复用本地引擎的服务注册 `decrypt`）。
    pub fn field_keys(&self) -> Option<&Arc<postgres::cipher::FieldKeyService>> {
        self.field_keys.as_ref()
    }

    /// 暴露 regex_patterns repo 给包装层（distributed coordinator 复用本地引擎的 repo 注册 `mask`）。
    pub fn regex_patterns(&self) -> Option<&Arc<dyn RegexPatternRepository>> {
        self.regex_patterns.as_ref()
    }

    /// 暴露 log_patterns repo 给包装层（distributed coordinator 复用本地引擎的 repo 注册 `extract_pattern`）。
    pub fn log_patterns(&self) -> Option<&Arc<dyn LogPatternRepository>> {
        self.log_patterns.as_ref()
    }

    /// 供分布式 coordinator 复用同一份归属校验：它自建 `SessionContext` 跑 final SQL，
    /// 不经过本引擎的 `execute`，拿不到这里的 `ensure_stream_in_org`。
    pub fn streams(&self) -> Option<&Arc<dyn StreamRepository>> {
        self.streams.as_ref()
    }

    pub fn catalog_source(&self) -> Option<&Arc<CatalogQuerySource>> {
        self.catalog_source.as_ref()
    }
}

#[async_trait]
impl BatchQueryEngine for DataFusionEngine {
    #[tracing::instrument(
        name = "query.datafusion",
        skip_all,
        fields(otel.kind = "internal", molesignal.query.engine = "datafusion")
    )]
    async fn execute_batches(&self, req: QueryRequest) -> Result<QueryBatches> {
        execute::run_batches(self, req).await
    }
}

#[async_trait]
impl QueryEngine for DataFusionEngine {
    #[tracing::instrument(
        name = "query.datafusion",
        skip_all,
        fields(otel.kind = "internal", molesignal.query.engine = "datafusion")
    )]
    async fn execute(&self, req: QueryRequest) -> Result<QueryResult> {
        execute::run(self, req, None).await
    }

    async fn execute_dataset(
        &self,
        req: QueryRequest,
        dataset_type: DatasetTypeId,
    ) -> Result<QueryResult> {
        execute::run(self, req, Some(dataset_type)).await
    }

    /// search inspector：注册 schema-only 空表后规划，返回优化后逻辑计划文本（不读数据）。
    async fn explain(&self, req: QueryRequest) -> Result<String> {
        let StreamHint { name, stream_type } = req.stream.clone().ok_or_else(|| {
            Error::invalid("query.stream hint is required; caller must name the target table")
        })?;

        // 提示写成当前版本视图的名字，说的就是视图所属的流。
        let name = current_views::base_stream(&name).map_or(name, str::to_string);

        if let Some(streams) = &self.streams {
            ensure_stream_in_org(
                streams.as_ref(),
                &req.org_id,
                &name,
                stream_type,
                req.time_range,
            )
            .await?;
        }

        let (_sample, statement) = parse_sample_hint(&req.statement);

        functions::validate_match_text_fields(
            self.streams.as_deref(),
            &req,
            &name,
            stream_type,
            &statement,
        )
        .await?;

        let rewritten_sql = rewrite_match_calls(&statement);

        let ctx =
            crate::infra::query::analyzer::query_session(self.max_result_rows, self.parallelism);
        ctx.register_udaf(crate::infra::query::udafs::approx_topk_udf());

        if let Some(svc) = &self.field_keys {
            let keys = svc.decrypt_map(&req.org_id).await?;
            ctx.register_udf(crate::infra::query::udfs::build_decrypt_udf(keys));
        }

        if rewritten_sql.contains("mask(")
            && let Some(repo) = &self.regex_patterns
        {
            let pats = repo.list(&req.org_id).await.unwrap_or_default();
            let masker = Masker::compile(pats.into_iter().map(|p| (p.pattern, p.replacement)));
            ctx.register_udf(build_mask_udf(Arc::new(masker)));
        }

        if rewritten_sql.contains("extract_pattern(")
            && let Some(repo) = &self.log_patterns
        {
            let pats = repo.list(&req.org_id).await.unwrap_or_default();

            let rows: Vec<(String, String, i32)> = pats
                .into_iter()
                .map(|p| (p.regex, p.category, p.priority))
                .collect();

            ctx.register_udf(build_extract_pattern_udf(compile_patterns(rows)));
        }

        // 注册 schema-only 空表（仅规划，不读 parquet）。
        let Some(streams) = &self.streams else {
            return Err(Error::invalid("explain requires a stream catalog"));
        };

        let mut tables: Vec<(String, StreamTypeEnum)> = vec![(name.clone(), stream_type)];
        let views = current_views::mentioned(&rewritten_sql);

        for tref in extract_referenced_tables(&rewritten_sql).unwrap_or_default() {
            // 当前版本视图读它所属的流。
            let table: &str = current_views::base_stream(&tref.name).unwrap_or(tref.name.as_str());

            if table == name || tables.iter().any(|(known, _)| known == table) {
                continue;
            }

            if let Some(st) = resolve_stream_type(streams.as_ref(), &req.org_id, table).await {
                // 与 execute 一致：引用到不可查询的 stream 时明确拒绝（plan 阶段也不放行）。
                ensure_stream_in_org(streams.as_ref(), &req.org_id, table, st, req.time_range)
                    .await?;
                tables.push((table.to_string(), st));
            }
        }

        for (tname, st) in &tables {
            let Some(def) = streams.get(&req.org_id, tname, *st).await.ok() else {
                continue;
            };

            let schema = crate::infra::storage::arrow_schema::to_arrow(&def.schema);
            let mem = Arc::new(
                MemTable::try_new(schema, vec![vec![]])
                    .map_err(|e| Error::internal(format!("explain memtable: {e}")))?,
            );
            ctx.register_table(TableReference::bare(tname.clone()), mem.clone())
                .map_err(|e| Error::internal(format!("explain register: {e}")))?;

            for view in views.iter().filter(|view| view.base() == tname.as_str()) {
                view.register(&ctx, mem.clone())?;
            }
        }

        let plan = ctx
            .sql(&rewritten_sql)
            .await
            .map_err(|e| {
                tracing::warn!(error = %e, sql = %rewritten_sql, "explain planning failed");
                Error::invalid("query could not be planned: check the SQL syntax and that every referenced field exists in the stream")
            })?
            .into_optimized_plan()
            .map_err(|e| Error::internal(format!("optimize plan: {e}")))?;

        Ok(format!("{plan}"))
    }
}

/// 查 `(org_id, name)` 在哪个 StreamType 下存在：依次试 Logs / Metrics / Traces / Extend。
/// 都不存在返 None，JOIN planner 会把该表跳过（DataFusion 之后报 "table not found"）。
async fn resolve_stream_type(
    streams: &dyn StreamRepository,
    org_id: &Id,
    name: &str,
) -> Option<StreamTypeEnum> {
    for st in [
        StreamTypeEnum::LOGS,
        StreamTypeEnum::METRICS,
        StreamTypeEnum::TRACES,
        StreamTypeEnum::EXTEND,
    ] {
        if streams.get(org_id, name, st).await.is_ok() {
            return Some(st);
        }
    }

    None
}
