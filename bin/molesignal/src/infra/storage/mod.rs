// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! parquet + object_store 实现。
//!
//! - [`object`]：基于 `object_store` 抽象的对象存储客户端
//! - [`parquet::writer`]：把 Arrow RecordBatch 序列化为 parquet 并上传
//! - [`parquet::reader`]：从对象存储下载 parquet 并解析为 Arrow
//! - [`compactor`]：周期合并小文件 + retention 扫描
//! - [`org_scoped_store`]：把共享读存储限定到单个组织前缀的只读视图（存储层隔离）

pub mod arrow_schema;
pub(crate) mod background;
pub mod catalog_cleanup;
pub mod compactor;
pub mod downsample;
pub mod filters;
pub mod index_bundle;
pub mod index_rebuild;
pub mod layout;
pub mod manifest;
pub mod minute_counts;
pub mod object;
pub mod object_gc;
pub mod object_reader;
pub mod org_scoped_store;
pub mod parquet;
pub mod reconciler;
pub mod series_index;
pub mod write_metrics;
