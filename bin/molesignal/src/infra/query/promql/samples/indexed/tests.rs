// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

use arrow::{
    array::{BooleanArray, Int64Array},
    datatypes::{Field, Schema as ArrowSchema},
};
use domain::{
    metrics::{MemoryMetricDirectory, MetricDirectory, MetricObservation},
    storage::{
        DataSegment, DatasetState, IndexPolicy, PartitionPolicy, PhysicalDataset,
        PhysicalDatasetId, QueryFile, StoragePolicy, primary_dataset_type, type_id,
    },
    stream::{FieldDef, FieldType, Schema, StreamDefinition, StreamIndexType},
};
use kernel::{ids::Id, time::TimestampMicros};
use object_store::memory::InMemory;

use super::*;
use crate::infra::storage::parquet::writer::ParquetWriter;

const SECOND: i64 = 1_000_000;

/// The hour the samples start in.
const HOUR: i64 = 1_797_811_200 * SECOND;

struct Sample {
    time: i64,
    metric: &'static str,
    host: Option<String>,
    zone: Option<&'static str>,
    monotonic: Option<bool>,
    value: Option<i64>,
}

/// An hour of three metrics: hosts with and without a zone, a gauge that says it goes down, a
/// counter that starts again, a time written twice and rows without a value. The hosts are sampled
/// `together`, or each at a time of its own.
fn samples(hour: i64, together: bool) -> Vec<Sample> {
    let mut samples = Vec::new();

    for host in 0..7_i64 {
        for step in 0..240_i64 {
            let own = if together { 0 } else { host };
            let time = HOUR + hour * 3_600 * SECOND + step * 15 * SECOND + own;
            let zone = [Some("x"), Some("y"), None][host as usize % 3];

            let row = |metric, monotonic, value| Sample {
                time,
                metric,
                host: (host > 0).then(|| format!("host-{host}")),
                zone,
                monotonic,
                value,
            };

            samples.push(row(
                "requests",
                None,
                Some((hour * 240 + step) % 200 * host),
            ));
            samples.push(row("load", Some(false), Some((step * 7 + host) % 31)));

            if host < 3 {
                samples.push(row("up", None, (step % 5 != 0).then_some(1)));
            }

            if step == 100 {
                samples.push(row(
                    "requests",
                    None,
                    Some((hour * 240 + step) % 200 * host),
                ));
            }
        }
    }

    samples
}

fn batch(samples: &[Sample]) -> RecordBatch {
    let times = samples.iter().map(|sample| sample.time).collect::<Vec<_>>();
    let times = TimestampMicrosecondArray::from(times).with_timezone("UTC");
    let metrics = StringArray::from_iter_values(samples.iter().map(|sample| sample.metric));
    let hosts = samples.iter().map(|sample| sample.host.as_deref());
    let zones = samples.iter().map(|sample| sample.zone);
    let monotonic = samples.iter().map(|sample| sample.monotonic);
    let values = samples.iter().map(|sample| sample.value);

    let schema = ArrowSchema::new(vec![
        Field::new("_timestamp", times.data_type().clone(), false),
        Field::new(METRIC_NAME_FIELD, DataType::Utf8, false),
        Field::new("host", DataType::Utf8, true),
        Field::new("zone", DataType::Utf8, true),
        Field::new("metric_monotonic", DataType::Boolean, true),
        Field::new("value", DataType::Int64, true),
    ]);

    RecordBatch::try_new(
        Arc::new(schema),
        vec![
            Arc::new(times),
            Arc::new(metrics),
            Arc::new(hosts.collect::<StringArray>()),
            Arc::new(zones.collect::<StringArray>()),
            Arc::new(monotonic.collect::<BooleanArray>()),
            Arc::new(values.collect::<Int64Array>()),
        ],
    )
    .unwrap()
}

fn stream() -> StreamDefinition {
    let field = |name: &str, data_type| FieldDef {
        name: name.into(),
        data_type,
        nullable: true,
        index_type: StreamIndexType::None,
        encrypted: false,
    };

    StreamDefinition {
        id: Id::new(),
        org_id: Id::from_string("org"),
        name: "metrics".into(),
        stream_type: StreamType::METRICS,
        schema: Schema {
            fields: vec![
                field(METRIC_NAME_FIELD, FieldType::Utf8),
                field("host", FieldType::Utf8),
                field("zone", FieldType::Utf8),
                field("metric_monotonic", FieldType::Bool),
                field("value", FieldType::Int64),
            ],
        },
        retention: None,
        created_at: TimestampMicros(0),
        updated_at: TimestampMicros(0),
    }
}

/// Two hours of samples, a file each.
async fn written(store: Arc<dyn ObjectStore>, together: bool) -> Vec<DataSegment> {
    let stream = stream();

    let dataset = PhysicalDataset {
        id: PhysicalDatasetId::generate(),
        organization_id: stream.org_id.clone(),
        logical_stream_id: stream.id.clone(),
        dataset_type: primary_dataset_type(StreamType::METRICS).unwrap(),
        dataset_type_version: 1,
        partition_policy: PartitionPolicy::default(),
        storage_policy: StoragePolicy::default(),
        index_policy: IndexPolicy {
            indexers: Vec::new(),
        },
        catalog_version: 0,
        state: DatasetState::Active,
        created_at_micros: 0,
        updated_at_micros: 0,
    };

    let mut segments = Vec::new();

    for hour in 0..2 {
        segments.extend(
            ParquetWriter::new(store.clone())
                .write_compaction_catalog(&stream, &dataset, batch(&samples(hour, together)))
                .await
                .unwrap(),
        );
    }

    segments
}

fn sample_file(segment: &DataSegment, indexed: bool, window: (i64, i64)) -> SampleFile {
    let index = segment
        .auxiliaries
        .iter()
        .find(|artifact| artifact.artifact_type.as_str() == type_id::builtin::ARTIFACT_SERIES_INDEX)
        .expect("a metric segment has a series index");

    SampleFile {
        object_key: segment.primary.object.key.as_str().to_owned(),
        size_bytes: segment.primary.object.size_bytes,
        series_key: indexed.then(|| index.object.key.as_str().to_owned()),
        first_us: segment.time_range.start.0,
        cut: segment.time_range.start.0 <= window.0 || segment.time_range.end.0 > window.1,
    }
}

async fn index_of(store: &Arc<dyn ObjectStore>, segment: &DataSegment) -> Arc<SeriesIndex> {
    let file = sample_file(segment, true, (0, i64::MAX));

    SeriesIndexCache::default()
        .get(store.as_ref(), &file.series_key.unwrap())
        .await
        .unwrap()
}

/// Reads the files for the selector, by their series indexes or by their label columns.
async fn read<S: SeriesSink + Send + 'static>(
    store: &Arc<dyn ObjectStore>,
    segments: &[DataSegment],
    selector: &str,
    window: (i64, i64),
    indexed: bool,
) -> Vec<(LabelSet, S)> {
    let Expr::VectorSelector(vs) = parser::parse(selector).unwrap() else {
        panic!("not a selector: {selector}");
    };

    let filter = MetricFilter::of(&vs);

    let columns = [
        "_timestamp",
        "value",
        METRIC_NAME_FIELD,
        "host",
        "zone",
        "metric_monotonic",
    ];

    let read = FileRead {
        reader: Arc::new(ParquetReader::new(store.clone())),
        store: store.clone(),
        window,
        projection: Some(Arc::from(columns.map(str::to_string))),
        equals: Arc::from(page_equals(&filter, &vs.matchers)),
        series: SeriesIndexCache::default(),
    };

    let selector = Selector {
        matchers: Arc::new(vs.matchers.clone()),
        filter: Arc::new(filter.clone()),
    };

    let mut builder =
        SeriesBuilder::<S>::new(&vs.matchers, &filter, window.0, window.1, usize::MAX);

    let files = segments
        .iter()
        .map(|segment| sample_file(segment, indexed, window))
        .collect();

    let joined = read
        .joined_files(files, &selector, &mut builder, None, |_| Ok(()))
        .await
        .unwrap();

    assert!(joined);
    builder.finish(None)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_series_index_reads_what_the_label_columns_do() {
    for together in [true, false] {
        index_reads_as_label_columns(together).await;
    }
}

async fn index_reads_as_label_columns(together: bool) {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let segments = written(store.clone(), together).await;
    let index = index_of(&store, &segments[0]).await;

    assert_eq!(index.has_times(), together);

    let windows = [
        (HOUR - SECOND, HOUR + 7_200 * SECOND),
        (HOUR + 3_000 * SECOND, HOUR + 3_900 * SECOND),
        (HOUR + 1_490 * SECOND, HOUR + 1_510 * SECOND),
        (HOUR - 9 * SECOND, HOUR - SECOND),
    ];

    for selector in [
        "requests",
        "load",
        "up",
        "missing",
        r#"requests{host="host-3"}"#,
        r#"requests{host=""}"#,
        r#"requests{host!="host-3",zone=~"x|y"}"#,
        r#"load{zone=""}"#,
        r#"load{rack=""}"#,
        r#"load{rack="1"}"#,
        r#"{host="host-1"}"#,
        r#"{__name__=~"l.*|up",zone!~"y"}"#,
        r#"{zone="x" or host="host-1"}"#,
    ] {
        for window in windows {
            let plain = |series: Vec<(LabelSet, Series)>| {
                series
                    .into_iter()
                    .map(|(labels, series)| (labels, series.samples, series.sample_metadata))
                    .collect::<Vec<_>>()
            };

            let by_labels = read(&store, &segments, selector, window, false).await;
            let by_index = read(&store, &segments, selector, window, true).await;

            assert_eq!(
                plain(by_index),
                plain(by_labels),
                "{selector} in {window:?}, sampled together: {together}"
            );
        }
    }

    let requests = read::<Series>(&store, &segments, "requests", windows[0], true).await;

    assert_eq!(requests.len(), 7);
    assert!(
        requests
            .iter()
            .all(|(_, series)| series.samples.len() == 480)
    );
}

/// A file whose index has a label the query does not know is read by its label columns, and an
/// index without a series of the selector leaves the file unread.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_index_is_used_only_when_it_says_enough() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let segments = written(store.clone(), true).await;
    let index = index_of(&store, &segments[0]).await;
    let whole = (0, i64::MAX);

    let rows_read = |metric: &str, columns: &[&str], window| {
        let columns = columns.iter().map(ToString::to_string).collect::<Vec<_>>();

        let selector = Selector {
            matchers: Arc::new(Matchers::empty()),
            filter: Arc::new(MetricFilter::Name(metric.into())),
        };

        let pieces = pieces(&index, &selector, Some(&columns), window)?;
        let rows = pieces.iter().flat_map(|piece| &piece.runs).map(Run::len);
        Some(rows.sum::<usize>())
    };

    let labels = &["host", "zone"];

    assert_eq!(rows_read("load", labels, whole), Some(7 * 240));
    assert_eq!(rows_read("load", &["host"], whole), None);
    assert_eq!(rows_read("missing", labels, whole), Some(0));

    // Five minutes of every host: twenty samples each, and none before the hour.
    let five_minutes = (HOUR + 600 * SECOND, HOUR + 900 * SECOND);

    assert_eq!(rows_read("load", labels, five_minutes), Some(7 * 20));
    assert_eq!(rows_read("load", labels, (0, HOUR - 1)), Some(0));
}

/// An aggregation reads its series with the labels it groups by and gets what it would from all of
/// them, for a selector and for a function folded as it is read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_aggregation_groups_the_same_by_the_labels_it_asks_for() {
    struct Written(Vec<DataSegment>);

    #[async_trait]
    impl QueryFileSource for Written {
        async fn find(
            &self,
            org_id: &Id,
            stream: &str,
            stream_type: StreamType,
            _range: TimeRange,
        ) -> Result<Vec<QueryFile>> {
            let files = self.0.iter().map(|segment| QueryFile {
                id: Id::new(),
                org_id: org_id.clone(),
                stream: stream.into(),
                stream_type,
                dataset_type: primary_dataset_type(StreamType::METRICS).unwrap(),
                object_key: segment.primary.object.key.as_str().to_owned(),
                checksum: None,
                etag: None,
                time_range: segment.time_range,
                rows: segment.row_count,
                size_bytes: segment.primary.object.size_bytes,
                min_values: Default::default(),
                max_values: Default::default(),
                value_sets: Default::default(),
                address_ranges: Default::default(),
                null_counts: Default::default(),
                indexed_at_micros: None,
                shard: None,
                clustering: Default::default(),
            });

            Ok(files.collect())
        }
    }

    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let segments = written(store.clone(), true).await;
    let directory = Arc::new(MemoryMetricDirectory::default());

    let observed = ["requests", "load"].map(|metric| MetricObservation {
        metric_name: metric.into(),
        metric_kind: None,
        labels: vec!["host".into(), "zone".into()],
        first_seen: TimestampMicros(HOUR),
        last_seen: TimestampMicros(HOUR + 7_200 * SECOND),
    });

    directory.record(&stream(), &observed).await.unwrap();

    let engine =
        PromQLEngine::new(Arc::new(Written(segments)), store).with_metric_directory(directory);
    let at = HOUR + 4_000 * SECOND;

    let request = QueryRequest {
        org_id: Id::from_string("org"),
        language: domain::query::QueryLanguage::Promql,
        statement: String::new(),
        time_range: TimeRange::new(TimestampMicros(at), TimestampMicros(at)),
        stream: None,
        limit: None,
        step: None,
        federation_clusters: Vec::new(),
    };

    let value = |query: String| {
        let (engine, request) = (&engine, &request);

        async move {
            let expr = parser::parse(&query).unwrap();

            engine.eval(&expr, request, at).await.map(|vector| {
                vector
                    .items
                    .into_iter()
                    .map(|(labels, value)| (labels, format!("{value:.9}")))
                    .collect::<BTreeMap<_, _>>()
            })
        }
    };

    for operand in [
        "requests",
        "(load)",
        "rate(requests[30m])",
        "increase(load[30m])",
        "irate(requests{host!=\"host-3\"}[10m])",
        "max_over_time(load[10m])",
    ] {
        for by in [
            "",
            "by (zone)",
            "by (zone, host)",
            "by (__name__)",
            "by (rack)",
        ] {
            let asked = value(format!("sum {by} ({operand})")).await.unwrap();
            // `sort` keeps its operand as it is, and is not looked through.
            let whole = value(format!("sum {by} (sort({operand}))")).await.unwrap();

            assert!(!asked.is_empty(), "sum {by} ({operand})");
            assert_eq!(asked, whole, "sum {by} ({operand})");
        }
    }

    // Two metrics of the same host become one series once the name is dropped.
    let error = value(r#"sum by (zone) (rate({__name__=~"requests|load"}[30m]))"#.into())
        .await
        .unwrap_err();

    assert!(error.to_string().contains("same labelset"), "{error}");
}
