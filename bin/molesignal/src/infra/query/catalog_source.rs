// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Query snapshot bridge from logical streams to FileCatalog segments plus local buffers.

use std::{collections::HashMap, ops::Range, sync::Arc};

use arrow::{array::RecordBatch, datatypes::SchemaRef};
use async_trait::async_trait;
use bytes::Bytes;
use domain::{
    storage::{
        ArtifactRole, ArtifactState, CatalogSnapshot, DatasetTypeId, FileCatalog,
        OrganizationScope, PhysicalDataset, PhysicalDatasetId, QueryFile, QueryFileSource,
        primary_dataset_type, type_id,
    },
    stream::{StreamDefinition, StreamRepository, StreamType},
};
use kernel::{Error, Result, ids::Id, time::TimeRange};
use moka::sync::Cache;
use object_store::path::Path;

use crate::infra::{
    intake::{BufferPool, buffer_pool::align_to_schema, physical_schema},
    storage::{
        arrow_schema,
        filters::{FilterRef, Filters},
        index_bundle::SectionRef,
        manifest::{PartitionManifestReader, bloom_key, minute_counts_key},
        minute_counts::MinuteCountsKeys,
        object_reader::ObjectReader,
    },
};

mod artifact_keys;
mod reading;
mod segment_sizes;

use artifact_keys::{
    segment_filter_key, segment_minute_counts_keys, segment_series_key, segment_tantivy_index,
};
pub use segment_sizes::SegmentSize;

#[derive(Debug, Clone)]
pub struct QueryDatasetSnapshot {
    pub dataset_id: PhysicalDatasetId,
    pub dataset_type: DatasetTypeId,
    pub catalog_version: u64,
    pub schema: SchemaRef,
    pub files: Vec<QueryFile>,
    /// Bytes occupied by ready index artifacts in this snapshot.
    pub index_bytes: u64,
    /// Primary object key → key of the index bundle holding the segment's Tantivy index.
    pub tantivy_indexes: HashMap<String, String>,
    /// Segment id of a sealed partition → object key of that partition's Bloom filters.
    pub bloom_keys: HashMap<String, String>,
    /// Segment id → where the segment's own filters lie, in its index bundle.
    pub filter_keys: HashMap<String, FilterRef>,
    /// Segment id → where the segment's minute counts are kept.
    pub minute_count_keys: HashMap<String, MinuteCountsKeys>,
    /// Segment id → where the segment's series lie, in its index bundle.
    pub series_keys: HashMap<String, SectionRef>,
    pub buffered_batches: Vec<RecordBatch>,
}

#[derive(Debug, Clone, Default)]
pub struct StreamStorageSnapshot {
    pub datasets: Vec<QueryDatasetSnapshot>,
}

#[derive(Debug, Clone)]
pub struct StreamSnapshotSelection {
    pub stream: StreamDefinition,
    pub dataset_types: Vec<DatasetTypeId>,
}

impl StreamSnapshotSelection {
    pub fn new(stream: StreamDefinition, dataset_types: impl Into<Vec<DatasetTypeId>>) -> Self {
        Self {
            stream,
            dataset_types: dataset_types.into(),
        }
    }
}

impl StreamStorageSnapshot {
    pub fn files(&self) -> Vec<QueryFile> {
        self.datasets
            .iter()
            .flat_map(|dataset| dataset.files.iter().cloned())
            .collect()
    }

    pub fn buffered_batches(&self) -> Vec<RecordBatch> {
        self.datasets
            .iter()
            .flat_map(|dataset| dataset.buffered_batches.iter().cloned())
            .collect()
    }

    pub fn dataset(&self, dataset_type: &DatasetTypeId) -> Option<&QueryDatasetSnapshot> {
        self.datasets
            .iter()
            .find(|dataset| dataset.dataset_type == *dataset_type)
    }
}

/// The buffer snapshot is deliberately captured before the repeatable-read Catalog snapshot.
/// Checkpoints from the latter then remove any in-flight generation that became committed between
/// the two observations.
pub struct CatalogQuerySource {
    catalog: Arc<dyn FileCatalog>,
    buffers: Arc<BufferPool>,
    streams: Arc<dyn StreamRepository>,
    object_reader: Arc<ObjectReader>,
    manifests: Arc<PartitionManifestReader>,
    /// The datasets each stream was last seen to have, by stream id. They hardly ever change, and
    /// a snapshot made with them says whether they did.
    datasets: Cache<String, Arc<Vec<PhysicalDataset>>>,
}

/// Streams whose datasets are remembered.
const REMEMBERED_STREAMS: u64 = 10_000;

impl CatalogQuerySource {
    /// The filters at `filters`, beside a sealed partition's manifest or in a segment's index
    /// bundle, if any.
    pub async fn partition_blooms(&self, filters: &FilterRef) -> Result<Option<Arc<Filters>>> {
        self.manifests.blooms(filters).await
    }

    /// The bytes of `ranges` of the object at `key`, read from the store itself: the slices of
    /// block filters are a few hundred bytes each, far smaller than the blocks of the range cache.
    pub async fn read_ranges(&self, key: &str, ranges: &[Range<u64>]) -> Result<Vec<Bytes>> {
        self.object_reader
            .origin()
            .get_ranges(&Path::from(key), ranges)
            .await
            .map_err(|error| Error::internal(format!("read {key}: {error}")))
    }

    pub async fn intake_usage(
        &self,
        organization_id: &Id,
    ) -> Result<Vec<domain::storage::DatasetIntakeUsage>> {
        self.catalog
            .intake_usage(&OrganizationScope::new(organization_id.clone()))
            .await
    }

    pub fn new(
        catalog: Arc<dyn FileCatalog>,
        buffers: Arc<BufferPool>,
        streams: Arc<dyn StreamRepository>,
        object_reader: Arc<ObjectReader>,
        manifests: Arc<PartitionManifestReader>,
    ) -> Self {
        Self {
            catalog,
            buffers,
            streams,
            object_reader,
            manifests,
            datasets: Cache::new(REMEMBERED_STREAMS),
        }
    }

    pub async fn snapshot_by_name(
        &self,
        organization_id: &Id,
        stream_name: &str,
        stream_type: StreamType,
        dataset_types: &[DatasetTypeId],
        time_range: TimeRange,
    ) -> Result<StreamStorageSnapshot> {
        let stream = self
            .streams
            .get(organization_id, stream_name, stream_type)
            .await?;

        self.snapshot_stream(&stream, dataset_types, time_range)
            .await
    }

    /// Current logical schema for distributed readers that receive an explicit file list.
    /// Parquet schema adaptation fills columns absent from older files with nulls.
    pub async fn logical_arrow_schema(
        &self,
        organization_id: &Id,
        stream_name: &str,
        stream_type: StreamType,
    ) -> Result<SchemaRef> {
        let stream = self
            .streams
            .get(organization_id, stream_name, stream_type)
            .await?;

        Ok(arrow_schema::to_arrow(&stream.schema))
    }

    /// Register an explicit distributed-query projection with the shared immutable object reader.
    pub fn register_query_file(&self, file: &QueryFile) -> Result<()> {
        if let Some(object) = file.stored_object() {
            self.object_reader.register(&file.org_id, &object)?;
        }

        Ok(())
    }

    pub async fn snapshot_stream(
        &self,
        stream: &StreamDefinition,
        dataset_types: &[DatasetTypeId],
        time_range: TimeRange,
    ) -> Result<StreamStorageSnapshot> {
        self.snapshot_streams(
            &[StreamSnapshotSelection::new(
                stream.clone(),
                dataset_types.to_vec(),
            )],
            time_range,
        )
        .await?
        .pop()
        .ok_or_else(|| Error::internal("catalog stream snapshot omitted selection"))
    }

    /// Capture buffers for every selected logical stream first, then resolve all of their
    /// physical datasets through one repeatable-read FileCatalog snapshot.
    pub async fn snapshot_streams(
        &self,
        selections: &[StreamSnapshotSelection],
        time_range: TimeRange,
    ) -> Result<Vec<StreamStorageSnapshot>> {
        let Some(first) = selections.first() else {
            return Ok(Vec::new());
        };

        if selections
            .iter()
            .any(|selection| selection.stream.org_id != first.stream.org_id)
        {
            return Err(Error::invalid(
                "one catalog snapshot cannot span multiple organizations",
            ));
        }

        let scope = OrganizationScope::new(first.stream.org_id.clone());

        // The datasets seen last time come first. When they changed since, they are listed anew.
        let read = match self
            .read_catalog(&scope, selections, time_range, true)
            .await?
        {
            Some(read) => Some(read),
            None => {
                self.read_catalog(&scope, selections, time_range, false)
                    .await?
            }
        };

        let Some((selected_by_stream, buffer_snapshots, catalog)) = read else {
            return Err(Error::not_found("a dataset of the queried stream"));
        };

        let mut manifest_segments = HashMap::new();

        for dataset in &catalog.datasets {
            let mut segments = Vec::new();
            let mut bloom_keys = HashMap::new();
            let mut counts_keys = HashMap::new();

            for pointer in &dataset.manifests {
                let manifest = self.manifests.load(pointer).await?;
                let key = bloom_key(&pointer.object.key);
                let counts_key = minute_counts_key(&pointer.object.key);

                for segment in manifest
                    .segments
                    .iter()
                    .filter(|segment| segment.time_range.overlaps(time_range))
                {
                    bloom_keys.insert(segment.id.as_str().to_owned(), key.clone());
                    counts_keys.insert(segment.id.as_str().to_owned(), counts_key.clone());
                    segments.push(segment.clone());
                }
            }

            let sealed = (segments, bloom_keys, counts_keys);
            manifest_segments.insert(dataset.dataset_id.clone(), sealed);
        }

        let mut output = Vec::with_capacity(selections.len());

        for (selection, selected) in selections.iter().zip(selected_by_stream) {
            let mut datasets = Vec::with_capacity(selected.len());

            for (_, dataset) in selected {
                datasets.push(build_dataset_snapshot(
                    &selection.stream,
                    &dataset,
                    &catalog,
                    manifest_segments.remove(&dataset.id).unwrap_or_default(),
                    buffer_snapshots
                        .get(&dataset.id)
                        .cloned()
                        .unwrap_or_default(),
                    time_range,
                    &self.object_reader,
                )?);
            }

            output.push(StreamStorageSnapshot { datasets });
        }

        Ok(output)
    }
}

/// Segments of sealed partitions, with the object key of each one's Bloom filters.
/// A dataset's segments of sealed partitions, with the objects of their partitions by segment id:
/// the filters and the minute counts.
type Sealed = (
    Vec<domain::storage::DataSegment>,
    HashMap<String, String>,
    HashMap<String, String>,
);

fn build_dataset_snapshot(
    stream: &StreamDefinition,
    dataset: &PhysicalDataset,
    catalog: &CatalogSnapshot,
    (manifest_segments, bloom_keys, counts_keys): Sealed,
    buffer_batches: Vec<crate::infra::intake::BufferedRecordBatch>,
    time_range: TimeRange,
    object_reader: &ObjectReader,
) -> Result<QueryDatasetSnapshot> {
    let dataset_type = dataset.dataset_type.clone();

    let snapshot = catalog
        .dataset(&dataset.id)
        .ok_or_else(|| Error::internal(format!("catalog omitted dataset {}", dataset.id)))?;

    let segments = snapshot
        .segments
        .iter()
        .cloned()
        .chain(manifest_segments)
        .collect::<Vec<_>>();

    for segment in &segments {
        object_reader.register_segment(&stream.org_id, segment)?;
    }

    let files = segments
        .iter()
        .map(|segment| segment_to_query_file(stream, &dataset_type, segment))
        .collect::<Result<Vec<_>>>()?;

    let tantivy_indexes = segments.iter().filter_map(segment_tantivy_index).collect();
    let filter_keys = segments.iter().filter_map(segment_filter_key).collect();
    let series_keys = segments.iter().filter_map(segment_series_key).collect();
    let minute_count_keys = segments
        .iter()
        .filter_map(|segment| segment_minute_counts_keys(segment, &counts_keys))
        .collect();

    let physical_stream = physical_schema::project(stream, &dataset_type);
    let target_schema = arrow_schema::to_arrow(&physical_stream.schema);
    let mut visible_buffers = Vec::new();

    for buffered in buffer_batches {
        let committed = snapshot.committed_sequence(
            &buffered.writer.writer_node_id,
            buffered.writer.writer_epoch,
        );

        if let Some(batch) = buffered
            .visible_after(committed, time_range)
            .map_err(|error| Error::internal(format!("filter buffer snapshot: {error}")))?
        {
            visible_buffers.push(
                align_to_schema(batch, &target_schema)
                    .map_err(|error| Error::internal(format!("align buffer schema: {error}")))?,
            );
        }
    }

    Ok(QueryDatasetSnapshot {
        dataset_id: dataset.id.clone(),
        dataset_type,
        catalog_version: snapshot.catalog_version,
        schema: target_schema,
        index_bytes: segments
            .iter()
            .flat_map(|segment| &segment.auxiliaries)
            .filter(|artifact| {
                artifact.role == ArtifactRole::Index && artifact.state == ArtifactState::Ready
            })
            .fold(0_u64, |total, artifact| {
                total.saturating_add(artifact.object.size_bytes)
            }),
        files,
        tantivy_indexes,
        bloom_keys,
        filter_keys,
        minute_count_keys,
        series_keys,
        buffered_batches: visible_buffers,
    })
}

fn segment_to_query_file(
    stream: &StreamDefinition,
    dataset_type: &DatasetTypeId,
    segment: &domain::storage::DataSegment,
) -> Result<QueryFile> {
    let primary = &segment.primary;

    if primary.role != ArtifactRole::PrimaryData
        || primary.state != ArtifactState::Ready
        || primary.artifact_type.as_str() != type_id::builtin::ARTIFACT_PARQUET
        || primary.format_version != 1
    {
        return Err(Error::internal(format!(
            "active segment {} has no supported ready Parquet primary Artifact",
            segment.id
        )));
    }

    Ok(QueryFile {
        id: segment.id.0.clone(),
        org_id: stream.org_id.clone(),
        stream: stream.name.clone(),
        stream_type: stream.stream_type,
        dataset_type: dataset_type.clone(),
        object_key: primary.object.key.as_str().to_owned(),
        checksum: Some(primary.object.checksum.clone()),
        etag: primary.object.etag.clone(),
        time_range: segment.time_range,
        rows: segment.row_count,
        size_bytes: primary.object.size_bytes,
        min_values: segment.column_stats.min_values.clone(),
        max_values: segment.column_stats.max_values.clone(),
        value_sets: segment.column_stats.value_sets.clone(),
        address_ranges: segment.column_stats.address_ranges.clone(),
        null_counts: segment.column_stats.null_counts.clone(),
        indexed_at_micros: segment.column_stats.indexed_at_micros,
        shard: (!segment.column_stats.partitions.is_empty()).then(|| domain::storage::FileShard {
            partitions: segment.column_stats.partitions.clone(),
            shard: segment.partition.shard,
        }),
        clustering: segment.column_stats.clustering.clone(),
    })
}

/// Read-only query projection backed by FileCatalog snapshots and immutable manifests.
#[async_trait]
impl QueryFileSource for CatalogQuerySource {
    async fn find(
        &self,
        org_id: &Id,
        stream: &str,
        stream_type: StreamType,
        time_range: TimeRange,
    ) -> Result<Vec<QueryFile>> {
        let dataset_type = primary_dataset_type(stream_type)?;
        self.find_dataset(org_id, stream, stream_type, dataset_type, time_range)
            .await
    }

    async fn find_dataset(
        &self,
        org_id: &Id,
        stream: &str,
        stream_type: StreamType,
        dataset_type: DatasetTypeId,
        time_range: TimeRange,
    ) -> Result<Vec<QueryFile>> {
        Ok(self
            .snapshot_by_name(
                org_id,
                stream,
                stream_type,
                std::slice::from_ref(&dataset_type),
                time_range,
            )
            .await?
            .dataset(&dataset_type)
            .map(|dataset| dataset.files.clone())
            .unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use domain::{
        intake::RawEvent,
        storage::{
            CommitFlush, OrganizationScope, WalSequence, WriterEpoch, WriterNodeId,
            type_id::builtin,
        },
        stream::{FieldDef, FieldType, Schema, StreamIndexType},
    };
    use kernel::time::TimestampMicros;
    use object_store::memory::InMemory;
    use serde_json::json;

    use super::*;
    use crate::infra::{
        intake::{BufferWriter, dataset_resolver::test_support::test_catalog_and_resolver},
        storage::parquet::writer::ParquetWriter,
    };

    struct OneStream(StreamDefinition);

    #[async_trait]
    impl StreamRepository for OneStream {
        async fn create(&self, definition: StreamDefinition) -> Result<StreamDefinition> {
            Ok(definition)
        }

        async fn update_schema(&self, _id: &Id, _schema: Schema) -> Result<()> {
            Ok(())
        }

        async fn get(
            &self,
            organization_id: &Id,
            name: &str,
            stream_type: StreamType,
        ) -> Result<StreamDefinition> {
            if self.0.org_id == *organization_id
                && self.0.name == name
                && self.0.stream_type == stream_type
            {
                Ok(self.0.clone())
            } else {
                Err(Error::not_found(format!("stream {name}")))
            }
        }

        async fn list(&self, organization_id: &Id) -> Result<Vec<StreamDefinition>> {
            Ok((self.0.org_id == *organization_id)
                .then(|| self.0.clone())
                .into_iter()
                .collect())
        }

        async fn delete(&self, _id: &Id) -> Result<()> {
            Ok(())
        }
    }

    fn metric_stream() -> StreamDefinition {
        StreamDefinition {
            id: Id::new(),
            org_id: Id::from_string("org-a"),
            name: "cpu".into(),
            stream_type: StreamType::METRICS,
            schema: Schema {
                fields: vec![FieldDef {
                    name: "value".into(),
                    data_type: FieldType::Float64,
                    nullable: false,
                    index_type: StreamIndexType::None,
                    encrypted: false,
                }],
            },
            retention: None,
            created_at: TimestampMicros(0),
            updated_at: TimestampMicros(0),
        }
    }

    fn event(timestamp: i64, value: f64) -> RawEvent {
        RawEvent {
            timestamp: TimestampMicros(timestamp),
            fields: [("value".to_string(), json!(value))].into_iter().collect(),
        }
    }

    fn local_object_reader() -> Arc<ObjectReader> {
        let store: Arc<dyn object_store::ObjectStore> = Arc::new(InMemory::new());
        ObjectReader::build(store, "local", &settings::ObjectCacheSettings::default()).unwrap()
    }

    fn local_manifest_reader(objects: Arc<ObjectReader>) -> Arc<PartitionManifestReader> {
        Arc::new(PartitionManifestReader::new(objects, 1024 * 1024))
    }

    #[tokio::test]
    async fn one_catalog_snapshot_filters_inflight_rows_by_writer_checkpoint() {
        let stream = metric_stream();
        let buffers = Arc::new(BufferPool::new());
        let (catalog, resolver) = test_catalog_and_resolver();
        let raw_type = primary_dataset_type(stream.stream_type).unwrap();
        let rollup_type = DatasetTypeId::builtin(builtin::DATASET_METRIC_ROLLUP);
        let raw = resolver.resolve(&stream, raw_type.clone()).await.unwrap();
        let rollup = resolver
            .resolve(&stream, rollup_type.clone())
            .await
            .unwrap();
        let writer = BufferWriter::new(WriterNodeId::new("node-a"), WriterEpoch(7));

        let raw_buffer = buffers.get_or_create_dataset(&stream, raw.clone()).unwrap();
        let generation = {
            let mut records = raw_buffer.records().lock().await;
            for sequence in 1..=2 {
                records
                    .push_with_position(
                        &event(sequence * 10, sequence as f64),
                        &writer,
                        WalSequence(sequence as u64),
                    )
                    .unwrap();
            }
            let generation = records.begin_flush().unwrap().unwrap();
            records
                .push_with_position(&event(30, 3.0), &writer, WalSequence(3))
                .unwrap();
            generation
        };
        let rollup_buffer = buffers
            .get_or_create_dataset(&stream, rollup.clone())
            .unwrap();
        rollup_buffer
            .records()
            .lock()
            .await
            .push_with_position(&event(40, 4.0), &writer, WalSequence(1))
            .unwrap();

        let provenance = generation.provenance();
        let segments = ParquetWriter::new(Arc::new(InMemory::new()))
            .flush_catalog(
                &stream,
                &raw.dataset,
                &provenance,
                generation.batch.clone(),
                None,
            )
            .await
            .unwrap();
        catalog
            .commit_flush(
                &OrganizationScope::new(stream.org_id.clone()),
                CommitFlush {
                    dataset_id: raw.dataset.id.clone(),
                    publisher_epoch: provenance.writer_epoch,
                    provenance,
                    segments,
                },
            )
            .await
            .unwrap();
        let objects = local_object_reader();
        let source = CatalogQuerySource::new(
            catalog.clone(),
            buffers,
            Arc::new(OneStream(stream.clone())),
            objects.clone(),
            local_manifest_reader(objects),
        );
        let snapshot = source
            .snapshot_stream(
                &stream,
                &[raw_type.clone(), rollup_type.clone()],
                TimeRange::new(TimestampMicros(0), TimestampMicros(100)),
            )
            .await
            .unwrap();

        assert_eq!(
            catalog.snapshot_calls(),
            1,
            "both datasets share one snapshot"
        );
        assert_eq!(snapshot.datasets.len(), 2);
        let raw_snapshot = snapshot.dataset(&raw_type).unwrap();
        assert_eq!(raw_snapshot.files.len(), 1);
        assert_eq!(raw_snapshot.files[0].rows, 2);
        assert_eq!(
            raw_snapshot
                .buffered_batches
                .iter()
                .map(RecordBatch::num_rows)
                .sum::<usize>(),
            1,
            "checkpoint removes the in-flight rows already covered by the catalog segment"
        );
        assert_eq!(
            snapshot
                .dataset(&rollup_type)
                .unwrap()
                .buffered_batches
                .iter()
                .map(RecordBatch::num_rows)
                .sum::<usize>(),
            1
        );
    }

    #[tokio::test]
    async fn a_dataset_added_after_the_datasets_were_remembered_is_read() {
        let stream = metric_stream();
        let (catalog, resolver) = test_catalog_and_resolver();
        let raw_type = primary_dataset_type(stream.stream_type).unwrap();
        let rollup_type = DatasetTypeId::builtin(builtin::DATASET_METRIC_ROLLUP);
        let types = [raw_type.clone(), rollup_type.clone()];
        let objects = local_object_reader();

        let source = CatalogQuerySource::new(
            catalog.clone(),
            Arc::new(BufferPool::new()),
            Arc::new(OneStream(stream.clone())),
            objects.clone(),
            local_manifest_reader(objects),
        );

        let read = async || {
            let range = TimeRange::new(TimestampMicros(0), TimestampMicros(100));

            source
                .snapshot_stream(&stream, &types, range)
                .await
                .unwrap()
                .datasets
                .into_iter()
                .map(|dataset| dataset.dataset_type)
                .collect::<Vec<_>>()
        };

        assert_eq!(read().await, Vec::<DatasetTypeId>::new());

        resolver.resolve(&stream, raw_type.clone()).await.unwrap();
        assert_eq!(read().await, vec![raw_type.clone()]);
        assert_eq!(read().await, vec![raw_type.clone()]);

        resolver
            .resolve(&stream, rollup_type.clone())
            .await
            .unwrap();
        assert_eq!(read().await, vec![raw_type, rollup_type]);
    }

    #[tokio::test]
    async fn multiple_logical_streams_share_one_catalog_snapshot() {
        let first = metric_stream();
        let mut second = metric_stream();
        second.id = Id::new();
        second.name = "memory".into();
        let buffers = Arc::new(BufferPool::new());
        let (catalog, resolver) = test_catalog_and_resolver();
        let raw_type = primary_dataset_type(first.stream_type).unwrap();
        resolver.resolve(&first, raw_type.clone()).await.unwrap();
        resolver.resolve(&second, raw_type.clone()).await.unwrap();
        let objects = local_object_reader();
        let source = CatalogQuerySource::new(
            catalog.clone(),
            buffers,
            Arc::new(OneStream(first.clone())),
            objects.clone(),
            local_manifest_reader(objects),
        );

        let snapshots = source
            .snapshot_streams(
                &[
                    StreamSnapshotSelection::new(first, vec![raw_type.clone()]),
                    StreamSnapshotSelection::new(second, vec![raw_type]),
                ],
                TimeRange::new(TimestampMicros(0), TimestampMicros(100)),
            )
            .await
            .unwrap();

        assert_eq!(snapshots.len(), 2);
        assert_eq!(catalog.snapshot_calls(), 1);
        assert!(
            snapshots
                .iter()
                .all(|snapshot| snapshot.datasets.len() == 1)
        );
    }
}
