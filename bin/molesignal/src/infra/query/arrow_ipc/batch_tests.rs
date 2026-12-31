// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

use arrow::{
    array::{
        ArrayRef, AsArray, BinaryArray, BooleanArray, Date32Array, Decimal128Array,
        DictionaryArray, Float32Array, Float64Array, Int32Array, Int64Array, LargeStringArray,
        ListArray, NullArray, RecordBatch, StringViewArray, StructArray, TimestampMicrosecondArray,
        TimestampNanosecondArray, UInt64Array,
    },
    datatypes::{DataType, Field, Int32Type, Int64Type, Schema, SchemaRef},
    ipc::{reader::StreamReader, root_as_message},
};
use bytes::Bytes;
use domain::masking::ResultMasks;
use futures::{StreamExt, stream};
use kernel::{Error, Result};
use serde_json::{Map, Value, json};

use super::*;
use crate::infra::query::{arrow_json::batches_to_json, batches::QueryBatches};

/// A batch with a column of each type the engine may produce.
fn raw_batch() -> RecordBatch {
    let list = ListArray::from_iter_primitive::<Int64Type, _, _>(vec![
        Some(vec![Some(1), Some(2)]),
        None,
        Some(vec![]),
    ]);
    let tags = StructArray::from(vec![
        (
            Arc::new(Field::new("pod", DataType::Utf8, true)),
            Arc::new(arrow::array::StringArray::from(vec![
                Some("a-1"),
                None,
                Some("c"),
            ])) as ArrayRef,
        ),
        (
            Arc::new(Field::new("restarts", DataType::Int32, true)),
            Arc::new(Int32Array::from(vec![Some(0), Some(3), None])) as ArrayRef,
        ),
    ]);
    let dictionary: DictionaryArray<Int32Type> = vec![Some("api"), Some("web"), Some("api")]
        .into_iter()
        .collect();

    let columns: Vec<(&str, ArrayRef)> = vec![
        (
            "_timestamp",
            Arc::new(
                TimestampMicrosecondArray::from(vec![
                    1_764_900_000_000_000,
                    1_764_900_000_000_001,
                    1_764_900_000_000_002,
                ])
                .with_timezone("UTC"),
            ),
        ),
        (
            "at_ns",
            Arc::new(TimestampNanosecondArray::from(vec![
                Some(1_764_900_000_000_000_999),
                None,
                Some(-1_500),
            ])),
        ),
        (
            "count",
            Arc::new(Int32Array::from(vec![Some(1), None, Some(-7)])),
        ),
        ("big", Arc::new(UInt64Array::from(vec![1, 2, 3]))),
        (
            "ratio",
            Arc::new(Float32Array::from(vec![Some(0.1), Some(2.5), None])),
        ),
        (
            "value",
            Arc::new(Float64Array::from(vec![1.5, f64::NAN, f64::INFINITY])),
        ),
        (
            "ok",
            Arc::new(BooleanArray::from(vec![Some(true), None, Some(false)])),
        ),
        (
            "message",
            Arc::new(StringViewArray::from(vec![Some("日志"), Some(""), None])),
        ),
        (
            "long_text",
            Arc::new(LargeStringArray::from(vec!["x", "y", "z"])),
        ),
        (
            "day",
            Arc::new(Date32Array::from(vec![Some(20_000), None, Some(0)])),
        ),
        (
            "price",
            Arc::new(
                Decimal128Array::from(vec![Some(12_345), None, Some(-5)])
                    .with_precision_and_scale(10, 2)
                    .unwrap(),
            ),
        ),
        (
            "huge",
            Arc::new(
                Decimal128Array::from(vec![123_456_789_012_345_678_901_234_567_890_i128, 0, 1])
                    .with_precision_and_scale(38, 0)
                    .unwrap(),
            ),
        ),
        (
            "raw",
            Arc::new(BinaryArray::from(vec![
                Some(&b"\x01\xff"[..]),
                None,
                Some(&b""[..]),
            ])),
        ),
        ("ids", Arc::new(list)),
        ("tags", Arc::new(tags)),
        ("service", Arc::new(dictionary)),
        ("nothing", Arc::new(NullArray::new(3))),
    ];

    let schema = Schema::new(
        columns
            .iter()
            .map(|(name, column)| Field::new(*name, column.data_type().clone(), true))
            .collect::<Vec<_>>(),
    );

    RecordBatch::try_new(
        Arc::new(schema),
        columns.into_iter().map(|(_, column)| column).collect(),
    )
    .unwrap()
}

fn query(batches: Vec<Result<RecordBatch>>, schema: SchemaRef) -> QueryBatches {
    QueryBatches {
        schema,
        batches: Box::pin(stream::iter(batches)),
        scanned_rows: 1200,
    }
}

async fn written(
    query: QueryBatches,
    masks: Option<Arc<dyn ResultMasks>>,
) -> (Vec<Bytes>, Option<Finished>) {
    let finished = Arc::new(Mutex::new(None));
    let seen = finished.clone();
    let messages = encode_batches(query, masks, Instant::now(), move |done| {
        *seen.lock().unwrap() = Some(done);
    })
    .await
    .unwrap()
    .map(|message| message.unwrap())
    .collect::<Vec<_>>()
    .await;

    let finished = *finished.lock().unwrap();

    (messages, finished)
}

/// The values a reader gets from the stream by the rules of `web/src/api/queryArrow.ts`: an `Int64`
/// as the nearest double, a marked field parsed as JSON.
fn read_back(messages: &[Bytes]) -> (Vec<String>, Vec<Vec<Value>>) {
    let stream = messages.concat();
    let reader = StreamReader::try_new(stream.as_slice(), None).unwrap();
    let schema = reader.schema();
    let columns = schema
        .fields()
        .iter()
        .map(|field| field.name().clone())
        .collect();
    let mut rows = Vec::new();

    for batch in reader {
        let batch = batch.unwrap();

        for row in 0..batch.num_rows() {
            rows.push(
                schema
                    .fields()
                    .iter()
                    .zip(batch.columns())
                    .map(|(field, column)| {
                        if column.is_null(row) {
                            return Value::Null;
                        }

                        match column.data_type() {
                            DataType::Null => Value::Null,
                            DataType::Boolean => Value::Bool(column.as_boolean().value(row)),
                            DataType::Int64 => {
                                json!(column.as_primitive::<Int64Type>().value(row) as f64)
                            }
                            DataType::Float64 => json!(
                                column
                                    .as_primitive::<arrow::datatypes::Float64Type>()
                                    .value(row)
                            ),
                            DataType::Utf8 => {
                                let text = column.as_string::<i32>().value(row);

                                if field.metadata().get(JSON_FIELD).map(String::as_str)
                                    == Some("true")
                                {
                                    serde_json::from_str(text).unwrap()
                                } else {
                                    Value::from(text)
                                }
                            }
                            other => panic!("the stream has a column of {other}"),
                        }
                    })
                    .collect(),
            );
        }
    }

    (columns, rows)
}

/// Every number as a double, as a browser holds it.
fn as_double(value: Value) -> Value {
    match value {
        Value::Number(number) => json!(number.as_f64().unwrap()),
        Value::Array(items) => Value::Array(items.into_iter().map(as_double).collect()),
        Value::Object(entries) => Value::Object(
            entries
                .into_iter()
                .map(|(key, value)| (key, as_double(value)))
                .collect::<Map<_, _>>(),
        ),
        other => other,
    }
}

/// The custom metadata of the stream's last message before its end.
fn stats(messages: &[Bytes]) -> Value {
    let last = messages.last().unwrap();
    let length = i32::from_le_bytes(last[4..8].try_into().unwrap()) as usize;
    let message = root_as_message(&last[8..8 + length]).unwrap();
    let entry = message.custom_metadata().unwrap().get(0);

    assert_eq!(entry.key(), Some(QUERY_METADATA));
    assert_eq!(message.header_as_record_batch().unwrap().length(), 0);

    serde_json::from_str(entry.value().unwrap()).unwrap()
}

#[tokio::test]
async fn a_reader_of_the_stream_has_what_the_json_answer_has() {
    let raw = raw_batch();
    let (messages, _) = written(query(vec![Ok(raw.clone())], raw.schema()), None).await;
    let (columns, rows) = read_back(&messages);
    let (json_columns, json_rows) = batches_to_json(&[raw]);

    assert_eq!(columns, json_columns);
    assert_eq!(
        rows.into_iter()
            .map(|row| as_double(Value::from(row)))
            .collect::<Vec<_>>(),
        json_rows
            .into_iter()
            .map(|row| as_double(Value::from(row)))
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn the_stream_ends_with_what_the_query_scanned_and_took() {
    let raw = raw_batch();
    let (messages, finished) = written(
        query(vec![Ok(raw.clone()), Ok(raw.clone())], raw.schema()),
        None,
    )
    .await;
    let finished = finished.expect("the end of the stream is reported");

    // The schema, two batches, and the stats message with the end.
    assert_eq!(messages.len(), 4);
    assert_eq!(finished.returned_rows, 6);
    assert_eq!(finished.scanned_rows, 1200);

    let stats = stats(&messages);

    assert_eq!(stats["scannedRows"], json!(1200));
    assert_eq!(stats["duration"], json!(finished.duration));

    let stream = messages.concat();
    let reader = StreamReader::try_new(stream.as_slice(), None).unwrap();
    let metadata: Value =
        serde_json::from_str(&reader.schema().metadata()[QUERY_METADATA]).unwrap();

    assert_eq!(metadata, json!({ "scannedRows": 1200 }));
}

struct MaskSecond;

impl ResultMasks for MaskSecond {
    fn masks(&self, index: usize) -> bool {
        index == 1
    }

    fn mask(&self, index: usize, value: &mut Value) {
        if index == 1 && !value.is_null() {
            *value = json!("***");
        }
    }
}

#[tokio::test]
async fn a_masked_column_goes_as_json_with_its_values_masked() {
    let schema = Arc::new(Schema::new(vec![
        Field::new("a", DataType::Int64, true),
        Field::new("b", DataType::Int64, true),
    ]));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(Int64Array::from(vec![1, 2])),
            Arc::new(Int64Array::from(vec![Some(3), None])),
        ],
    )
    .unwrap();

    let (messages, _) = written(query(vec![Ok(batch)], schema), Some(Arc::new(MaskSecond))).await;
    let stream = messages.concat();
    let reader = StreamReader::try_new(stream.as_slice(), None).unwrap();

    assert_eq!(reader.schema().field(1).metadata()[JSON_FIELD], "true");

    let (_, rows) = read_back(&messages);

    assert_eq!(
        rows,
        vec![
            vec![json!(1.0), json!("***")],
            vec![json!(2.0), Value::Null]
        ]
    );
}

#[tokio::test]
async fn a_query_that_fails_at_once_answers_with_its_error() {
    let schema = raw_batch().schema();
    let failing = query(vec![Err(Error::invalid("bad column"))], schema);

    let error = encode_batches(failing, None, Instant::now(), |_| {})
        .await
        .err()
        .expect("the error comes back before the stream");

    assert!(matches!(error, Error::InvalidArgument(_)));
}

#[tokio::test]
async fn a_query_that_fails_later_cuts_the_stream_short_and_reports_no_end() {
    let raw = raw_batch();
    let finished = Arc::new(Mutex::new(false));
    let seen = finished.clone();

    let messages = encode_batches(
        query(
            vec![Ok(raw.clone()), Err(Error::internal("disk gone"))],
            raw.schema(),
        ),
        None,
        Instant::now(),
        move |_| *seen.lock().unwrap() = true,
    )
    .await
    .unwrap()
    .collect::<Vec<_>>()
    .await;

    assert_eq!(messages.len(), 3);
    assert!(messages[2].is_err());
    assert!(!*finished.lock().unwrap());
}

#[tokio::test]
async fn a_query_without_rows_is_a_schema_the_stats_and_an_end() {
    let schema = raw_batch().schema();
    let (messages, finished) = written(query(Vec::new(), schema), None).await;
    let (columns, rows) = read_back(&messages);

    assert_eq!(columns.len(), 17);
    assert!(rows.is_empty());
    assert_eq!(finished.unwrap().returned_rows, 0);
}

const BATCH_SAMPLE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../contracts/query-arrow/batches.arrows"
);
const BATCH_SAMPLE_JSON: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../contracts/query-arrow/batches.json"
);

/// The web reads `batches.arrows` back into `batches.json`, the JSON answer for the same batch
/// (`web/src/api/queryArrow.test.ts`).
#[tokio::test]
async fn the_shared_batch_sample_reads_as_the_encoder_writes() {
    let raw = raw_batch();
    let (messages, finished) = written(query(vec![Ok(raw.clone())], raw.schema()), None).await;

    if std::env::var_os("MS_WRITE_ARROW_SAMPLE").is_some() {
        let (columns, rows) = batches_to_json(&[raw]);
        let sample = json!({
            "columns": columns,
            "rows": rows,
            "scannedRows": 1200,
            "duration": finished.unwrap().duration,
        });

        std::fs::write(BATCH_SAMPLE, messages.concat()).unwrap();
        std::fs::write(
            BATCH_SAMPLE_JSON,
            serde_json::to_string_pretty(&sample).unwrap() + "\n",
        )
        .unwrap();
    }

    let committed = std::fs::read(BATCH_SAMPLE)
        .expect("contracts/query-arrow/batches.arrows; see that folder's README");

    // `duration` differs from run to run; everything a reader decodes does not.
    assert_eq!(
        read_back(&[Bytes::from(committed)]),
        read_back(&messages),
        "the encoder no longer writes contracts/query-arrow/batches.arrows; see that folder's README"
    );
}
