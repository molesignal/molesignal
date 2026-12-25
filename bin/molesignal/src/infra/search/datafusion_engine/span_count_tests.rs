// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Counts and sums over spans, answered from the counts by service and status every span segment
//! gets, through the engine: nothing is read where the window cuts a file between minutes, and a
//! window that cuts a minute is scanned to the same answer.

use std::{collections::HashMap, sync::Arc};

use arrow::{
    array::{ArrayRef, Int64Array, RecordBatch, StringArray, TimestampMicrosecondArray},
    datatypes::{DataType, Field, Schema as ArrowSchema, TimeUnit},
};
use async_trait::async_trait;
use domain::{
    query::{QueryEngine, QueryLanguage, QueryRequest, StreamHint},
    storage::{
        DatasetState, FlushProvenance, PhysicalDataset, PhysicalDatasetId, QueryFile,
        QueryFileSource, SequenceRange, WalSequence, WriterEpoch, WriterNodeId, builtin_registry,
        primary_dataset_type, type_id,
    },
    stream::{
        FieldDef, FieldType, Schema, StreamDefinition, StreamIndexType, StreamRepository,
        StreamType,
    },
};
use kernel::{
    Error, Result,
    ids::Id,
    time::{TimeRange, TimestampMicros},
};
use object_store::{ObjectStore, local::LocalFileSystem};
use serde_json::{Value, json};

use super::DataFusionEngine;
use crate::infra::storage::parquet::writer::{FileLayout, ParquetWriter};

const MINUTE: i64 = 60_000_000;
const SECOND: i64 = 1_000_000;
/// The first span's time, an hour after the epoch.
const START: i64 = 60 * MINUTE;
const SPANS: i64 = 180;

/// A span a second for three minutes: `(time, service, status, duration)`.
fn spans() -> Vec<(i64, &'static str, &'static str, i64)> {
    (0..SPANS)
        .map(|span| {
            (
                START + span * SECOND,
                ["api", "web"][span as usize % 2],
                if span % 5 == 0 { "ERROR" } else { "OK" },
                1000 + span,
            )
        })
        .collect()
}

struct Files(Vec<QueryFile>);

#[async_trait]
impl QueryFileSource for Files {
    async fn find(&self, _: &Id, _: &str, _: StreamType, _: TimeRange) -> Result<Vec<QueryFile>> {
        Ok(self.0.clone())
    }
}

struct Streams(StreamDefinition);

#[async_trait]
impl StreamRepository for Streams {
    async fn create(&self, definition: StreamDefinition) -> Result<StreamDefinition> {
        Ok(definition)
    }

    async fn update_schema(&self, _: &Id, _: Schema) -> Result<()> {
        Ok(())
    }

    async fn get(&self, _: &Id, name: &str, _: StreamType) -> Result<StreamDefinition> {
        (name == self.0.name)
            .then(|| self.0.clone())
            .ok_or_else(|| Error::not_found("stream"))
    }

    async fn list(&self, _: &Id) -> Result<Vec<StreamDefinition>> {
        Ok(vec![self.0.clone()])
    }

    async fn delete(&self, _: &Id) -> Result<()> {
        Ok(())
    }
}

fn definition() -> StreamDefinition {
    let field = |name: &str, data_type| FieldDef {
        name: name.into(),
        data_type,
        nullable: true,
        index_type: StreamIndexType::None,
        encrypted: false,
    };

    StreamDefinition {
        id: Id::new(),
        org_id: Id::from_string("org-a"),
        name: "spans".into(),
        stream_type: StreamType::TRACES,
        schema: Schema {
            fields: vec![
                field("service.name", FieldType::Utf8),
                field("status_code", FieldType::Utf8),
                field("duration_ns", FieldType::Int64),
            ],
        },
        retention: None,
        created_at: TimestampMicros::now(),
        updated_at: TimestampMicros::now(),
    }
}

fn batch() -> RecordBatch {
    let spans = spans();

    let schema = ArrowSchema::new(vec![
        Field::new(
            "_timestamp",
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        ),
        Field::new("service.name", DataType::Utf8, true),
        Field::new("status_code", DataType::Utf8, true),
        Field::new("duration_ns", DataType::Int64, true),
    ]);

    let columns: Vec<ArrayRef> = vec![
        Arc::new(
            TimestampMicrosecondArray::from_iter_values(spans.iter().map(|span| span.0))
                .with_timezone("UTC"),
        ),
        Arc::new(StringArray::from_iter_values(
            spans.iter().map(|span| span.1),
        )),
        Arc::new(StringArray::from_iter_values(
            spans.iter().map(|span| span.2),
        )),
        Arc::new(Int64Array::from_iter_values(
            spans.iter().map(|span| span.3),
        )),
    ];

    RecordBatch::try_new(Arc::new(schema), columns).unwrap()
}

struct World {
    engine: DataFusionEngine,
    _directory: tempfile::TempDir,
}

/// One file of all the spans, written as a flush writes it.
async fn world() -> World {
    let directory = tempfile::tempdir().unwrap();
    let store: Arc<dyn ObjectStore> =
        Arc::new(LocalFileSystem::new_with_prefix(directory.path()).unwrap());
    let stream = definition();
    let dataset_type = primary_dataset_type(stream.stream_type).unwrap();

    let spec = builtin_registry()
        .dataset_type(&stream.stream_type, &dataset_type)
        .expect("built-in span dataset descriptor")
        .to_spec();

    let dataset = PhysicalDataset {
        id: PhysicalDatasetId::from_string(format!("fixture-{}", stream.id)),
        organization_id: stream.org_id.clone(),
        logical_stream_id: stream.id.clone(),
        dataset_type: dataset_type.clone(),
        dataset_type_version: spec.dataset_type_version,
        partition_policy: spec.partition_policy,
        storage_policy: spec.storage_policy,
        index_policy: spec.index_policy,
        catalog_version: 0,
        state: DatasetState::Active,
        created_at_micros: 0,
        updated_at_micros: 0,
    };

    let provenance = FlushProvenance::derive(
        WriterNodeId::new("node-a"),
        WriterEpoch(1),
        SequenceRange::new(WalSequence(1), WalSequence(2)),
    );

    let segment = ParquetWriter::new(store.clone())
        .flush_catalog_with_layout(
            &stream,
            &dataset,
            &provenance,
            batch(),
            &FileLayout::default(),
        )
        .await
        .expect("write the fixture")
        .remove(0);

    let counts = segment
        .auxiliaries
        .iter()
        .find(|artifact| {
            artifact.artifact_type.as_str() == type_id::builtin::ARTIFACT_MINUTE_COUNTS
        })
        .expect("a file of spans gets minute counts")
        .object
        .key
        .0
        .clone();

    let file = QueryFile {
        id: segment.id.0,
        org_id: stream.org_id.clone(),
        stream: stream.name.clone(),
        stream_type: stream.stream_type,
        dataset_type,
        object_key: segment.primary.object.key.0,
        checksum: Some(segment.primary.object.checksum),
        etag: segment.primary.object.etag,
        time_range: segment.time_range,
        rows: segment.row_count,
        size_bytes: segment.primary.object.size_bytes,
        min_values: segment.column_stats.min_values,
        max_values: segment.column_stats.max_values,
        value_sets: segment.column_stats.value_sets,
        address_ranges: segment.column_stats.address_ranges,
        null_counts: segment.column_stats.null_counts,
        indexed_at_micros: segment.column_stats.indexed_at_micros,
        shard: None,
        clustering: segment.column_stats.clustering,
    };

    let keys = HashMap::from([(file.id.as_str().to_owned(), counts)]);
    let source = Arc::new(Files(vec![file])) as Arc<dyn QueryFileSource>;

    World {
        engine: DataFusionEngine::new(source, store)
            .with_streams(Arc::new(Streams(stream)))
            .with_minute_count_keys(keys),
        _directory: directory,
    }
}

/// The result rows of `SELECT {select} WHERE … {rest}` over `[from, to)`, and the rows read.
async fn run(
    world: &World,
    select: &str,
    (from, to): (i64, i64),
    rest: &str,
) -> (Vec<Vec<Value>>, u64) {
    let request = QueryRequest {
        org_id: Id::from_string("org-a"),
        language: QueryLanguage::Sql,
        statement: format!(
            "SELECT {select} FROM spans WHERE CAST(_timestamp AS BIGINT)>={from} \
             AND CAST(_timestamp AS BIGINT)<{to} {rest}"
        ),
        time_range: TimeRange::new(TimestampMicros(from), TimestampMicros(to)),
        stream: Some(StreamHint {
            name: "spans".into(),
            stream_type: StreamType::TRACES,
        }),
        limit: Some(100),
        step: None,
        federation_clusters: Vec::new(),
    };

    let result = world.engine.execute(request).await.expect("query spans");
    (result.rows, result.scanned_rows)
}

/// The sum of the durations of the spans in `[from, to)` that `keep` keeps.
fn durations(
    (from, to): (i64, i64),
    keep: impl Fn(&(i64, &'static str, &'static str, i64)) -> bool,
) -> i64 {
    spans()
        .iter()
        .filter(|span| from <= span.0 && span.0 < to && keep(span))
        .map(|span| span.3)
        .sum()
}

#[tokio::test]
async fn whole_minutes_of_spans_are_answered_unread() {
    let world = world().await;
    let window = (START + MINUTE, START + 3 * MINUTE);

    let errors = |service: &'static str| {
        spans()
            .iter()
            .filter(|span| span.0 >= window.0 && span.1 == service && span.2 == "ERROR")
            .count()
    };

    assert_eq!(
        run(
            &world,
            "\"service.name\" AS service, COUNT(*) AS n",
            window,
            "AND status_code = 'ERROR' GROUP BY \"service.name\" ORDER BY service"
        )
        .await,
        (
            vec![
                vec![json!("api"), json!(errors("api"))],
                vec![json!("web"), json!(errors("web"))],
            ],
            0
        )
    );

    assert_eq!(
        run(&world, "SUM(duration_ns) AS n", window, "").await,
        (vec![vec![json!(durations(window, |_| true))]], 0)
    );

    assert_eq!(
        run(
            &world,
            "SUM(duration_ns) AS n",
            window,
            "AND \"service.name\" = 'web' AND status_code = 'OK'"
        )
        .await,
        (
            vec![vec![json!(
                durations(window, |span| span.1 == "web" && span.2 == "OK")
            )]],
            0
        )
    );
}

#[tokio::test]
async fn a_window_that_cuts_a_minute_is_scanned_to_the_same_sum() {
    let world = world().await;
    let window = (START + 30 * SECOND, START + 2 * MINUTE);

    let (rows, scanned) = run(&world, "SUM(duration_ns) AS n", window, "").await;
    assert_eq!(rows, vec![vec![json!(durations(window, |_| true))]]);
    assert_eq!(scanned, SPANS as u64);
}

#[tokio::test]
async fn the_sum_over_no_spans_is_null() {
    let world = world().await;
    let window = (START, START + 3 * MINUTE);

    let (rows, _) = run(
        &world,
        "SUM(duration_ns) AS n",
        window,
        "AND \"service.name\" = 'none'",
    )
    .await;

    assert_eq!(rows, vec![vec![Value::Null]]);
}
