// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! The functions a statement may call that depend on the organization: the full-text fields
//! `MATCH_TEXT` may name, and the UDFs that read its keys and patterns.

use std::sync::Arc;

use domain::{
    masking::Masker,
    query::QueryRequest,
    stream::{StreamIndexType, StreamRepository, StreamType as StreamTypeEnum},
};
use kernel::{Error, Result};

use super::DataFusionEngine;
use crate::infra::query::{
    tantivy_pruner::match_text_fields,
    udfs::{build_extract_pattern_udf, build_mask_udf, compile_patterns},
};

/// 校验 SQL 中所有 `MATCH_TEXT(field, ...)` 调用的字段前提（设计 D2/D3、spec
/// text-match-functions）：字段必须存在且显式/兼容配置为 `full_text`，
/// 否则查询失败并指明该字段未配置全文索引。
///
/// 校验落在 schema 上下文层（本函数由 `run` / `explain` 在 rewrite 前调用）；`streams` 为
/// None（引擎未注入 stream repo）时跳过——与既有无 schema 上下文的行为一致。
pub(super) async fn validate_match_text_fields(
    streams: Option<&dyn StreamRepository>,
    req: &QueryRequest,
    stream: &str,
    stream_type: StreamTypeEnum,
    sql: &str,
) -> Result<()> {
    let fields = match_text_fields(sql);

    if fields.is_empty() {
        return Ok(());
    }

    let Some(streams) = streams else {
        return Ok(());
    };

    let Ok(definition) = streams.get(&req.org_id, stream, stream_type).await else {
        return Ok(());
    };

    for field in fields {
        let configured = definition
            .schema
            .fields
            .iter()
            .any(|def| def.name == field && def.index_type == StreamIndexType::FullText);

        if !configured {
            return Err(Error::invalid(format!(
                "MATCH_TEXT: field `{field}` has no full-text index configured; \
                 configure `index_type = full_text` on a string field to enable full-text search"
            )));
        }
    }

    Ok(())
}

pub(super) async fn register_query_udfs(
    engine: &DataFusionEngine,
    req: &QueryRequest,
    statement: &str,
    ctx: &datafusion::prelude::SessionContext,
) -> Result<()> {
    if let Some(service) = &engine.field_keys {
        let keys = service.decrypt_map(&req.org_id).await?;
        ctx.register_udf(crate::infra::query::udfs::build_decrypt_udf(keys));
    }

    if statement.contains("extract_pattern(")
        && let Some(repository) = &engine.log_patterns
    {
        let patterns = repository.list(&req.org_id).await.unwrap_or_default();

        let rows = patterns
            .into_iter()
            .map(|pattern| (pattern.regex, pattern.category, pattern.priority))
            .collect();

        ctx.register_udf(build_extract_pattern_udf(compile_patterns(rows)));
    }

    if statement.contains("mask(")
        && let Some(repository) = &engine.regex_patterns
    {
        let patterns = repository.list(&req.org_id).await.unwrap_or_default();

        let masker = Masker::compile(
            patterns
                .into_iter()
                .map(|pattern| (pattern.pattern, pattern.replacement)),
        );

        ctx.register_udf(build_mask_udf(Arc::new(masker)));
    }

    Ok(())
}
