// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

use arrow::{
    array::{ArrayRef, Float64Array, Int64Array, RecordBatch},
    datatypes::{Field, Schema},
};
use object_store::{ObjectStoreExt, PutPayload, memory::InMemory};
use parquet::{
    arrow::ArrowWriter,
    basic::{Encoding, ZstdLevel},
    file::properties::{EnabledStatistics, WriterProperties},
    schema::types::ColumnPath,
};

use super::*;

const ROWS: usize = 2000;

/// How the test file is written.
#[derive(Clone, Copy)]
struct Written {
    nullable: bool,
    compression: Compression,
    encoding: Encoding,
    /// Every seventh value is left out.
    nulls: bool,
}

/// As a metrics file is written.
fn metrics() -> Written {
    Written {
        nullable: true,
        compression: Compression::ZSTD(ZstdLevel::default()),
        encoding: Encoding::BYTE_STREAM_SPLIT,
        nulls: false,
    }
}

fn value(row: usize) -> f64 {
    (row as f64).mul_add(1.5, -300.0) / 7.0
}

async fn file(written: Written, values: ArrayRef) -> (Arc<dyn ObjectStore>, u64) {
    let schema = Arc::new(Schema::new(vec![Field::new(
        "value",
        values.data_type().clone(),
        written.nullable,
    )]));

    let properties = WriterProperties::builder()
        .set_compression(written.compression)
        .set_statistics_enabled(EnabledStatistics::Page)
        .set_max_row_group_row_count(Some(700))
        .set_write_batch_size(100)
        .set_data_page_row_count_limit(100)
        .set_column_dictionary_enabled(ColumnPath::from("value"), false)
        .set_column_encoding(ColumnPath::from("value"), written.encoding)
        .build();

    let mut bytes = Vec::new();
    let mut writer = ArrowWriter::try_new(&mut bytes, schema.clone(), Some(properties)).unwrap();

    writer
        .write(&RecordBatch::try_new(schema, vec![values]).unwrap())
        .unwrap();

    writer.close().unwrap();

    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let size = bytes.len() as u64;

    store
        .put(&Path::from("file.parquet"), PutPayload::from(bytes))
        .await
        .unwrap();

    (store, size)
}

fn floats(written: Written) -> ArrayRef {
    Arc::new(Float64Array::from_iter(
        (0..ROWS).map(|row| (!written.nulls || row % 7 != 0).then(|| value(row))),
    ))
}

async fn read(written: Written, values: ArrayRef, rows: &[Range<u64>]) -> Option<Vec<f64>> {
    let (store, size) = file(written, values).await;
    let reader = ParquetReader::new(store.clone());

    let mut floats = reader
        .float_rows_from_store(&store, "file.parquet", size, "value", rows)
        .await
        .unwrap()?;

    let mut read = Vec::new();

    while let Some(values) = floats.next_rows().unwrap() {
        read.extend_from_slice(values);
    }

    Some(read)
}

/// Rows within a page, across pages and across row groups (of 700 rows, in pages of 100).
fn chosen() -> Vec<Range<u64>> {
    vec![0..5, 95..205, 250..251, 650..760, 1390..1410, 1999..2000]
}

fn expected(rows: &[Range<u64>]) -> Vec<f64> {
    rows.iter()
        .flat_map(|rows| rows.clone())
        .map(|row| value(row as usize))
        .collect()
}

#[tokio::test]
async fn the_chosen_rows_of_a_metrics_column_are_read() {
    let rows = chosen();
    let read = read(metrics(), floats(metrics()), &rows).await;

    assert_eq!(read, Some(expected(&rows)));
}

#[tokio::test]
async fn columns_without_levels_or_compression_are_read() {
    let rows = chosen();

    for written in [
        Written {
            nullable: false,
            ..metrics()
        },
        Written {
            compression: Compression::UNCOMPRESSED,
            ..metrics()
        },
    ] {
        let read = read(written, floats(written), &rows).await;
        assert_eq!(read, Some(expected(&rows)));
    }
}

#[tokio::test]
async fn every_row_can_be_read() {
    let rows = std::slice::from_ref(&(0..ROWS as u64));
    let read = read(metrics(), floats(metrics()), rows).await;

    assert_eq!(read, Some(expected(rows)));
}

#[tokio::test]
async fn no_row_reads_nothing() {
    let read = read(metrics(), floats(metrics()), &[]).await;

    assert_eq!(read, Some(Vec::new()));
}

/// Those are left to the Arrow reader.
#[tokio::test]
async fn other_columns_are_not_read_here() {
    let rows = chosen();
    let nulls = Written {
        nulls: true,
        ..metrics()
    };
    let plain = Written {
        encoding: Encoding::PLAIN,
        ..metrics()
    };
    let lz4 = Written {
        compression: Compression::LZ4_RAW,
        ..metrics()
    };

    for written in [nulls, plain, lz4] {
        assert_eq!(read(written, floats(written), &rows).await, None);
    }

    let integers: ArrayRef = Arc::new(Int64Array::from_iter_values(0..ROWS as i64));
    let plain_integers = Written {
        encoding: Encoding::PLAIN,
        ..metrics()
    };

    assert_eq!(read(plain_integers, integers, &rows).await, None);
}

#[tokio::test]
async fn a_column_the_file_lacks_is_not_read_here() {
    let (store, size) = file(metrics(), floats(metrics())).await;
    let reader = ParquetReader::new(store.clone());

    let floats = reader
        .float_rows_from_store(&store, "file.parquet", size, "other", &chosen())
        .await
        .unwrap();

    assert!(floats.is_none());
}

#[test]
fn byte_streams_join_into_doubles() {
    let values = [1.5f64, -0.0, f64::MAX, 1e-300, 42.0];
    let count = values.len();
    let mut streams = vec![0u8; count * 8];

    for (row, value) in values.iter().enumerate() {
        for (byte, stored) in value.to_le_bytes().into_iter().enumerate() {
            streams[byte * count + row] = stored;
        }
    }

    let mut joined_values = Vec::new();
    joined(&streams, count, 1..4, &mut joined_values);

    assert_eq!(
        joined_values
            .iter()
            .map(|value| value.to_bits())
            .collect::<Vec<_>>(),
        values[1..4]
            .iter()
            .map(|value| value.to_bits())
            .collect::<Vec<_>>()
    );
}
