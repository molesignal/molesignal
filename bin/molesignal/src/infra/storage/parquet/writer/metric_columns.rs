// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! How the columns of a metrics file are encoded.
//!
//! A metrics file is mostly its values and times: the label columns hold one value for hundreds of
//! rows (each series' rows sit together) and their dictionaries cost next to nothing. Values are
//! stored with the bytes of each float split into streams (`BYTE_STREAM_SPLIT`): the exponent and
//! high mantissa bytes of a series' samples hardly change, so zstd finds them, where a dictionary
//! of distinct floats gives up part way through a row group and stores the rest plain. Times are
//! the differences between one row and the next: they start over with every series, which costs
//! one large step a series.
//!
//! Pages hold [`PAGE_ROWS`] rows. zstd compresses each page alone, and a page of 1024 floats was
//! too small for it: on the metrics benchmark a file took 2.5 bytes a sample at 1024 rows a page
//! and 0.5–0.7 at 8192. A selector finds its rows in the series index, so a bigger page costs it
//! only the decoding of the rows around its series in that page, not more pages.

use arrow::datatypes::{DataType, Schema as ArrowSchema};
use parquet::{
    basic::Encoding, file::properties::WriterPropertiesBuilder, schema::types::ColumnPath,
};

use crate::infra::storage::arrow_schema::TS_COL;

/// Most rows a page of a metrics file holds.
pub(crate) const PAGE_ROWS: usize = 8192;

/// `properties` with the settings of a metrics file's columns, see the module documentation.
pub(super) fn encoded(
    properties: WriterPropertiesBuilder,
    schema: &ArrowSchema,
) -> WriterPropertiesBuilder {
    let mut properties = properties
        .set_write_batch_size(PAGE_ROWS)
        .set_data_page_row_count_limit(PAGE_ROWS);

    for field in schema.fields() {
        let column = ColumnPath::from(field.name().as_str());

        let encoding = match field.data_type() {
            DataType::Float64 | DataType::Float32 => Encoding::BYTE_STREAM_SPLIT,
            DataType::Timestamp(..) if field.name() == TS_COL => Encoding::DELTA_BINARY_PACKED,
            _ => continue,
        };

        properties = properties
            .set_column_dictionary_enabled(column.clone(), false)
            .set_column_encoding(column, encoding);
    }

    properties
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::{
        array::{Float64Array, RecordBatch, StringArray, TimestampMicrosecondArray},
        datatypes::{Field, TimeUnit},
    };
    use parquet::{
        arrow::{ArrowWriter, arrow_reader::ParquetRecordBatchReaderBuilder},
        file::properties::WriterProperties,
    };

    use super::*;

    /// Values are split into byte streams and times are differences, neither with a dictionary,
    /// labels keep theirs, and every row reads back as written.
    #[test]
    fn values_split_into_byte_streams_and_times_into_differences() {
        let rows = 3 * PAGE_ROWS;
        let schema = Arc::new(ArrowSchema::new(vec![
            Field::new(
                TS_COL,
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
            Field::new("instance", DataType::Utf8, false),
            Field::new("value", DataType::Float64, false),
        ]));

        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(
                    TimestampMicrosecondArray::from_iter_values(
                        (0..rows as i64).map(|row| (row % 360) * 10_000_000),
                    )
                    .with_timezone("UTC"),
                ),
                Arc::new(StringArray::from_iter_values(
                    (0..rows).map(|row| format!("host-{}", row / 360)),
                )),
                Arc::new(Float64Array::from_iter_values(
                    (0..rows).map(|row| row as f64 * 0.25),
                )),
            ],
        )
        .unwrap();

        let properties = encoded(WriterProperties::builder(), &schema).build();
        let mut bytes = Vec::new();
        let mut writer = ArrowWriter::try_new(&mut bytes, schema, Some(properties)).unwrap();
        writer.write(&batch).unwrap();
        writer.close().unwrap();

        let reader = ParquetRecordBatchReaderBuilder::try_new(bytes::Bytes::from(bytes)).unwrap();
        let group = reader.metadata().row_group(0);

        for (column, encoding, dictionary) in [
            (0, Encoding::DELTA_BINARY_PACKED, false),
            (1, Encoding::RLE_DICTIONARY, true),
            (2, Encoding::BYTE_STREAM_SPLIT, false),
        ] {
            let chunk = group.column(column);

            assert!(chunk.encodings().any(|used| used == encoding));
            assert_eq!(chunk.dictionary_page_offset().is_some(), dictionary);
        }

        let read = reader
            .with_batch_size(rows)
            .build()
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(read, batch);
    }
}
