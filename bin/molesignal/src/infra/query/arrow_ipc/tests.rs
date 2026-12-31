// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

use arrow::{
    array::{Array, AsArray, RecordBatch},
    datatypes::{DataType, Float64Type, Int64Type, SchemaRef},
    ipc::reader::StreamReader,
};
use bytes::Bytes;
use domain::query::QueryResult;
use kernel::Result;
use serde_json::{Value, json};

use super::{rows::BATCH_ROWS, *};

fn result(columns: &[&str], rows: Vec<Vec<Value>>) -> QueryResult {
    QueryResult {
        columns: columns.iter().map(|column| column.to_string()).collect(),
        rows,
        scanned_rows: 42,
        duration: 7,
        federation: None,
    }
}

fn messages(result: QueryResult) -> Vec<Bytes> {
    encode(result).unwrap().collect::<Result<Vec<_>>>().unwrap()
}

fn read(messages: &[Bytes]) -> (SchemaRef, Vec<RecordBatch>) {
    let stream = messages.concat();
    let reader = StreamReader::try_new(stream.as_slice(), None).unwrap();
    let schema = reader.schema();
    let batches = reader.collect::<std::result::Result<Vec<_>, _>>().unwrap();

    (schema, batches)
}

#[test]
fn each_column_takes_its_type_from_its_values() {
    let (schema, batches) = read(&messages(result(
        &["ts", "value", "service", "ok", "labels", "mixed", "nothing"],
        vec![
            vec![
                json!(1_700_000_000_000_000_i64),
                json!(1),
                json!("api"),
                json!(true),
                json!({"pod": "a"}),
                json!(1),
                Value::Null,
            ],
            vec![
                json!(1_700_000_000_000_001_i64),
                json!(2.5),
                Value::Null,
                json!(false),
                json!(["x"]),
                json!("one"),
                Value::Null,
            ],
        ],
    )));

    let types = schema
        .fields()
        .iter()
        .map(|field| field.data_type().clone())
        .collect::<Vec<_>>();

    assert_eq!(
        types,
        [
            DataType::Int64,
            DataType::Float64,
            DataType::Utf8,
            DataType::Boolean,
            DataType::Utf8,
            DataType::Utf8,
            DataType::Null,
        ]
    );
    assert!(schema.field(2).metadata().is_empty());
    assert_eq!(schema.field(4).metadata()[JSON_FIELD], "true");
    assert_eq!(schema.field(5).metadata()[JSON_FIELD], "true");

    let batch = &batches[0];

    assert_eq!(
        batch.column(0).as_primitive::<Int64Type>().value(1),
        1_700_000_000_000_001
    );
    assert_eq!(batch.column(1).as_primitive::<Float64Type>().value(0), 1.0);
    assert!(batch.column(2).is_null(1));
    assert_eq!(
        batch.column(4).as_string::<i32>().value(0),
        r#"{"pod":"a"}"#
    );
    assert_eq!(batch.column(5).as_string::<i32>().value(0), "1");
    assert_eq!(batch.column(5).as_string::<i32>().value(1), r#""one""#);
    assert_eq!(batch.column(6).len(), 2);
}

#[test]
fn the_schema_says_what_the_query_scanned_and_took() {
    let (schema, _) = read(&messages(result(&["a"], vec![vec![json!(1)]])));
    let metadata: Value = serde_json::from_str(&schema.metadata()[QUERY_METADATA]).unwrap();

    assert_eq!(metadata, json!({"scannedRows": 42, "duration": 7}));
}

#[test]
fn rows_go_in_batches_of_a_bounded_size() {
    let rows = (0..BATCH_ROWS as i64 + 5)
        .map(|index| vec![json!(index)])
        .collect();
    let messages = messages(result(&["n"], rows));

    // The schema, two batches and the end of the stream.
    assert_eq!(messages.len(), 4);

    let (_, batches) = read(&messages);
    let lengths = batches
        .iter()
        .map(|batch| batch.num_rows())
        .collect::<Vec<_>>();

    assert_eq!(lengths, [BATCH_ROWS, 5]);
}

#[test]
fn a_result_without_rows_or_columns_is_a_schema_and_an_end() {
    let (schema, batches) = read(&messages(result(&["a", "b"], Vec::new())));

    assert_eq!(schema.fields().len(), 2);
    assert!(batches.is_empty());

    let (schema, batches) = read(&messages(result(&[], vec![Vec::new()])));

    assert!(schema.fields().is_empty());
    assert!(batches.is_empty());
}

#[test]
fn a_short_row_has_no_value_in_the_columns_it_lacks() {
    let (_, batches) = read(&messages(result(
        &["a", "b"],
        vec![vec![json!(1), json!("x")], vec![json!(2)]],
    )));

    assert!(batches[0].column(1).is_null(1));
}

const SAMPLE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../contracts/query-arrow/sample.json"
));
const SAMPLE_STREAM: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../contracts/query-arrow/sample.arrows"
);

/// The web reads `sample.arrows` back into `sample.json` (`web/src/api/queryArrow.test.ts`).
#[test]
fn the_shared_sample_is_what_the_encoder_writes() {
    let sample: QueryResult = serde_json::from_str(SAMPLE).unwrap();
    let written = messages(sample).concat();

    if std::env::var_os("MS_WRITE_ARROW_SAMPLE").is_some() {
        std::fs::write(SAMPLE_STREAM, &written).unwrap();
    }

    let expected = std::fs::read(SAMPLE_STREAM)
        .expect("contracts/query-arrow/sample.arrows; see that folder's README");

    assert!(
        written == expected,
        "the encoder no longer writes contracts/query-arrow/sample.arrows; see that folder's README"
    );
}
