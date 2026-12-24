// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! How some columns of a trace file are encoded, besides what every file but those of metrics has
//! (see [`writer_properties`](super::writer_properties): differences for times and other integers,
//! and small dictionaries).
//!
//! A trace file is full of values no two spans share: times, durations, IDs. A dictionary of them
//! is given up once it is full, but stays in every row group, few of whose rows use it, and a
//! reader has to decompress it before it can decode any row. Opening one trace reads every column
//! for a handful of rows and would spend most of its time on dictionaries, so these columns have
//! none. Times and durations are not compressed either: their packed differences are smaller than
//! the compressed values and decode several times faster.

use arrow::datatypes::{DataType, Schema as ArrowSchema};
use parquet::{
    basic::Compression, file::properties::WriterPropertiesBuilder, schema::types::ColumnPath,
};

use crate::infra::storage::arrow_schema::TS_COL;

/// Times and durations: 64-bit integers that hardly ever repeat.
const TIMES: [&str; 4] = [
    TS_COL,
    "start_time_unix_nano",
    "end_time_unix_nano",
    "duration_ns",
];

/// Identifiers: text that hardly ever repeats, or only within a trace.
const IDS: [&str; 3] = ["trace_id", "span_id", "parent_span_id"];

/// `properties` with the settings of a trace file's columns, see the module documentation.
pub(super) fn encoded(
    properties: WriterPropertiesBuilder,
    schema: &ArrowSchema,
) -> WriterPropertiesBuilder {
    let mut properties = properties;

    for field in schema.fields() {
        let name = field.name().as_str();
        let column = || ColumnPath::from(name);

        let integer = matches!(field.data_type(), DataType::Int64 | DataType::Timestamp(..));

        if integer && TIMES.contains(&name) {
            // The packed differences are close to random bits: compressing them again costs time
            // and saves next to nothing.
            properties = properties
                .set_column_dictionary_enabled(column(), false)
                .set_column_compression(column(), Compression::UNCOMPRESSED);
        }

        if IDS.contains(&name) {
            properties = properties.set_column_dictionary_enabled(column(), false);
        }
    }

    properties
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::{
        array::{ArrayRef, Int64Array, RecordBatch, StringArray, TimestampMicrosecondArray},
        datatypes::Field,
    };
    use bytes::Bytes;
    use domain::stream::{Schema, StreamDefinition, StreamType, TextCompression};
    use kernel::{ids::Id, time::TimestampMicros};
    use parquet::{
        arrow::{ArrowWriter, arrow_reader::ParquetRecordBatchReaderBuilder},
        basic::Encoding,
    };

    use super::{
        super::{DICTIONARY_BYTES, writer_properties},
        *,
    };

    const ROWS: i64 = 20_000;

    /// Spans whose times, IDs and users are all different, and whose services are two.
    fn spans() -> RecordBatch {
        let text = |value: &dyn Fn(i64) -> String| -> ArrayRef {
            Arc::new(StringArray::from_iter_values((0..ROWS).map(value)))
        };

        let numbers = |value: &dyn Fn(i64) -> i64| -> ArrayRef {
            Arc::new(Int64Array::from_iter_values((0..ROWS).map(value)))
        };

        let times =
            TimestampMicrosecondArray::from_iter_values((0..ROWS).map(|row| row * 1_000 + row % 7))
                .with_timezone("UTC");

        let columns: Vec<(&str, ArrayRef)> = vec![
            (TS_COL, Arc::new(times)),
            ("duration_ns", numbers(&|row| row * 7_919 % 1_000_003)),
            ("http.response.status_code", numbers(&|row| 200 + row % 2)),
            ("bytes", numbers(&|row| -row * 31)),
            ("span_id", text(&|row| format!("{:016x}", row * 7_919))),
            ("service.name", text(&|row| format!("service-{}", row % 2))),
            ("user.id", text(&|row| format!("user-{row:012}"))),
        ];

        let fields: Vec<Field> = columns
            .iter()
            .map(|(name, values)| Field::new(*name, values.data_type().clone(), false))
            .collect();

        let values = columns.into_iter().map(|(_, values)| values).collect();
        RecordBatch::try_new(Arc::new(ArrowSchema::new(fields)), values).unwrap()
    }

    fn written(batch: &RecordBatch) -> Bytes {
        let schema = batch.schema();

        let stream = StreamDefinition {
            id: Id::new(),
            org_id: Id::from_string("org-1"),
            name: "spans".into(),
            stream_type: StreamType::TRACES,
            schema: Schema { fields: Vec::new() },
            retention: None,
            created_at: TimestampMicros::now(),
            updated_at: TimestampMicros::now(),
        };

        let properties = writer_properties(&stream, &schema, TextCompression::Lz4).build();

        let mut file = Vec::new();
        let mut writer = ArrowWriter::try_new(&mut file, schema, Some(properties)).unwrap();
        writer.write(batch).unwrap();
        writer.close().unwrap();
        file.into()
    }

    #[test]
    fn only_columns_of_repeated_values_keep_a_dictionary() {
        let batch = spans();
        let reader = ParquetRecordBatchReaderBuilder::try_new(written(&batch)).unwrap();
        let group = reader.metadata().row_group(0);

        let encodings = |name: &str| {
            let column = group
                .columns()
                .iter()
                .find(|column| column.column_path().parts() == [name.to_owned()])
                .unwrap();

            let dictionary = column
                .dictionary_page_offset()
                .map(|start| column.data_page_offset() - start);

            let packed = column
                .encodings()
                .any(|encoding| encoding == Encoding::DELTA_BINARY_PACKED);

            (dictionary, packed)
        };

        for name in [TS_COL, "duration_ns"] {
            assert_eq!(encodings(name), (None, true), "{name}");
        }

        assert_eq!(encodings("span_id"), (None, false));
        assert!(encodings("http.response.status_code").0.is_some());
        assert!(!encodings("http.response.status_code").1);
        assert!(encodings("service.name").0.is_some());

        for (name, packed) in [("user.id", false), ("bytes", true)] {
            let (dictionary, found) = encodings(name);
            let dictionary = dictionary.expect("a dictionary to begin with");

            assert!(
                dictionary < 2 * DICTIONARY_BYTES as i64,
                "{name}: {dictionary}"
            );
            assert_eq!(found, packed, "{name}");
        }
    }

    #[test]
    fn values_are_read_back_as_they_were() {
        let batch = spans();

        let read: Vec<RecordBatch> = ParquetRecordBatchReaderBuilder::try_new(written(&batch))
            .unwrap()
            .with_batch_size(ROWS as usize)
            .build()
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();

        assert_eq!(read, [batch]);
    }
}
