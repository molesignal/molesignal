// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Query engines（infra adapter 层）。
//!
//! - [`promql`]：PromQL 引擎。
//! - [`language_router`]：按查询语言在 SQL 与 PromQL 引擎间分发。
//! - [`catalog_source`]：Buffer-first + multi-Dataset FileCatalog 一致性快照。
//! - [`current_views`]：`rum_views_latest` / `rum_sessions_latest`，只看每个实体的最新版本。
//! - [`tantivy_pruner`]：基于显式 Tantivy Artifact 的候选裁剪。
//! - [`skip_pruner`]：基于 Segment 字段 min/max zone map 的候选裁剪。
//! - [`refutations`]：各剪枝步骤证明不成立的原子条件，按文件累积，条件树不可能成立的文件不读。
//! - [`remote`]：没有 querier 角色的节点把 SQL / PromQL 查询交给 querier 节点执行。
//! - [`planner`]：多租户 planner rewrite；当前由 `ensure_stream_in_org` 校验越权。
//! - [`parser`]：基于 sqlparser AST 的 base table 引用提取（change `sqlparser-join-planner`）。
//! - [`rewrite`]：query rewrite 框架（org_id 注入等）；当前 passthrough。
//! - [`scan_limit`]：`[querier].max_scan_rows` 单次读取行数上限。
//! - [`arrow_json`]：Arrow 查询结果到 JSON 行的类型映射。
//! - [`json_members`]：`json_text` / `json_keys`，读 JSON 列里的一层键。
//! - [`page_scan`]: counts rows on the encoded pages of Parquet files, for statements that need no more.
//! - [`executor`]：查询执行线程，DataFusion 计划在这里执行，不占用主 runtime。

pub mod analyzer;
pub mod arrow_ipc;
pub mod arrow_json;
pub mod batches;
pub mod catalog_source;
pub mod cidr;
pub mod contains;
pub mod current_views;
pub mod executor;
pub mod federated;
pub mod federation_cancel;
pub mod grants;
pub mod json_members;
pub mod language_router;
pub(crate) mod page_scan;
pub mod parquet_table;
pub mod planner;
pub mod promql;
pub mod refutations;
pub mod remote;
pub mod rewrite;
pub mod scan;
pub mod scan_limit;
pub mod skip_pruner;
pub mod sql_functions;
pub mod stats;
pub mod tantivy_pruner;
pub mod udafs;
pub mod udfs;

/// 转义一个 SQL 标识符，供双引号包裹后嵌入 SQL。调用方负责加外层引号：
/// `format!("FROM \"{}\"", escape_sql_ident(name))`。
///
/// 任何把流名拼进 SQL 的地方都必须过这里。流名可以含点，而 `default` 这类 SQL
/// 保留字只有被引号包裹才能出现在 `FROM` 后面；测试/内部仓库也可能构造更宽的名字。
pub fn escape_sql_ident(ident: &str) -> String {
    ident.replace('"', "\"\"")
}

#[cfg(test)]
mod ident_tests {
    use super::escape_sql_ident;

    #[test]
    fn escapes_embedded_double_quotes() {
        assert_eq!(escape_sql_ident(r#"we"ird"#), r#"we""ird"#);
        assert_eq!(escape_sql_ident("plain"), "plain");
        // 保留字与含点的名字本身不需要转义，靠调用方的外层引号生效。
        assert_eq!(escape_sql_ident("default"), "default");
        assert_eq!(escape_sql_ident("a.b"), "a.b");
    }
}
