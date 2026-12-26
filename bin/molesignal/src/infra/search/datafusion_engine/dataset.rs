// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! SQL 引擎内部物理数据集选择与 QueryFile 合并。

use std::{collections::HashMap, sync::Arc};

use arrow::array::RecordBatch;
use domain::{
    storage::{DatasetTypeId, QueryFile, QueryFileSource},
    stream::{StreamDefinition, StreamType},
};
use futures::future::try_join_all;
use kernel::{Error, Result, ids::Id, time::TimeRange};

use crate::infra::{
    query::catalog_source::{CatalogQuerySource, StreamStorageSnapshot},
    storage::{
        filters::FilterRef, minute_counts::MinuteCountsKeys, org_scoped_store::owned_by_org,
    },
};

pub(super) struct LoadedDataset {
    pub files: Vec<QueryFile>,
    /// Primary object key → key of the index bundle holding the segment's Tantivy index.
    pub tantivy_indexes: HashMap<String, String>,
    /// Segment id of a sealed partition → object key of that partition's Bloom filters.
    pub bloom_keys: HashMap<String, String>,
    /// Segment id → where the segment's own filters lie, in its index bundle.
    pub filter_keys: HashMap<String, FilterRef>,
    /// Segment id → where the segment's minute counts are kept.
    pub minute_count_keys: HashMap<String, MinuteCountsKeys>,
    pub buffered_batches: Vec<RecordBatch>,
}

pub(super) struct DatasetLoadSelection<'a> {
    pub organization_id: &'a Id,
    pub stream_name: &'a str,
    pub stream_type: StreamType,
    pub dataset_type: Option<DatasetTypeId>,
    pub time_range: TimeRange,
}

impl LoadedDataset {
    /// 拒绝不在本组织前缀里的候选：行数、分钟计数与索引都按 Catalog 给的 key 直接使用，不经过
    /// 组织限定的读取视图，混进来的别组织文件会被算进结果。错误不带被拒绝的 key。
    pub(super) fn ensure_owned_by(&self, organization_id: &Id) -> Result<()> {
        let sidecars = self
            .tantivy_indexes
            .values()
            .chain(self.bloom_keys.values())
            .chain(self.filter_keys.values().map(|filters| &filters.key))
            .chain(
                self.minute_count_keys
                    .values()
                    .flat_map(|keys| std::iter::once(&keys.own.key).chain(keys.sealed.as_ref())),
            );

        let foreign = self
            .files
            .iter()
            .map(|file| &file.object_key)
            .chain(sidecars)
            .any(|key| !owned_by_org(organization_id, key));

        if foreign {
            tracing::warn!(
                organization = %organization_id,
                "query candidate outside the organization's storage prefix was refused"
            );

            return Err(Error::forbidden(
                "a query candidate is outside the organization's storage prefix",
            ));
        }

        Ok(())
    }

    pub(super) fn from_catalog_snapshot(snapshot: StreamStorageSnapshot) -> Self {
        let mut files = snapshot.files();

        files.sort_by(|left, right| {
            right
                .time_range
                .end
                .cmp(&left.time_range.end)
                .then_with(|| right.id.0.cmp(&left.id.0))
        });

        files.dedup_by(|left, right| left.id == right.id);

        Self {
            files,
            tantivy_indexes: snapshot.tantivy_indexes(),
            bloom_keys: snapshot.bloom_keys(),
            filter_keys: snapshot.filter_keys(),
            minute_count_keys: snapshot.minute_count_keys(),
            buffered_batches: snapshot.buffered_batches(),
        }
    }
}

pub(super) async fn load(
    repository: &Arc<dyn QueryFileSource>,
    catalog_source: Option<&Arc<CatalogQuerySource>>,
    explicit_tantivy_indexes: &HashMap<String, String>,
    explicit_minute_count_keys: &HashMap<String, MinuteCountsKeys>,
    definition: Option<&StreamDefinition>,
    selection: DatasetLoadSelection<'_>,
) -> Result<LoadedDataset> {
    let DatasetLoadSelection {
        organization_id,
        stream_name,
        stream_type,
        dataset_type,
        time_range,
    } = selection;

    if let (Some(source), Some(definition)) = (catalog_source, definition) {
        let dataset_types = match dataset_type.clone() {
            Some(dataset_type) => vec![dataset_type],
            None => domain::storage::logical_query_dataset_types(stream_type)?,
        };

        let snapshot = source
            .snapshot_stream(definition, &dataset_types, time_range)
            .await?;

        return Ok(LoadedDataset::from_catalog_snapshot(snapshot));
    }

    let (mut files, buffered_batches) = if let Some(dataset_type) = dataset_type {
        (
            repository
                .find_dataset(
                    organization_id,
                    stream_name,
                    stream_type,
                    dataset_type,
                    time_range,
                )
                .await?,
            Vec::new(),
        )
    } else {
        let lookups = domain::storage::logical_query_dataset_types(stream_type)?
            .into_iter()
            .map(|dataset_type| {
                repository.find_dataset(
                    organization_id,
                    stream_name,
                    stream_type,
                    dataset_type,
                    time_range,
                )
            });

        (
            try_join_all(lookups).await?.into_iter().flatten().collect(),
            Vec::new(),
        )
    };

    files.sort_by(|left, right| {
        right
            .time_range
            .end
            .cmp(&left.time_range.end)
            .then_with(|| right.id.0.cmp(&left.id.0))
    });

    files.dedup_by(|left, right| left.id == right.id);

    Ok(LoadedDataset {
        files,
        tantivy_indexes: explicit_tantivy_indexes.clone(),
        bloom_keys: HashMap::new(),
        filter_keys: HashMap::new(),
        minute_count_keys: explicit_minute_count_keys.clone(),
        buffered_batches,
    })
}
