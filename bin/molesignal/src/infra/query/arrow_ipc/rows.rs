// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! A result already in JSON rows as an Arrow IPC stream: a cached result, a PromQL answer, a
//! federated query. Each column takes its type from the values it holds.

use std::{collections::HashMap, sync::Arc};

use arrow::{
    array::RecordBatch,
    datatypes::{Schema, SchemaRef},
    ipc::writer::StreamWriter,
};
use bytes::Bytes;
use domain::query::QueryResult;
use kernel::Result;
use serde_json::{Map, Value};

use super::{QUERY_METADATA, ipc_error, kind::Kind};

/// Rows per record batch.
pub(super) const BATCH_ROWS: usize = 8192;

/// The result as the messages of an Arrow IPC stream: the schema, a record batch per 8192 rows,
/// and the end of the stream. A batch is encoded only when the one before it has been taken.
pub fn encode(result: QueryResult) -> Result<Messages> {
    let mut kinds = vec![Kind::Null; result.columns.len()];

    for row in &result.rows {
        for (kind, cell) in kinds.iter_mut().zip(row) {
            *kind = kind.with(cell);
        }
    }

    let fields = result
        .columns
        .iter()
        .zip(&kinds)
        .map(|(name, kind)| kind.field(name))
        .collect::<Vec<_>>();
    let schema = Arc::new(Schema::new(fields).with_metadata(HashMap::from([(
        QUERY_METADATA.to_string(),
        metadata(&result).to_string(),
    )])));

    let mut writer = StreamWriter::try_new(Vec::new(), &schema).map_err(ipc_error)?;
    let header = Bytes::from(std::mem::take(writer.get_mut()));

    Ok(Messages {
        header: Some(header),
        writer: Some(writer),
        schema,
        kinds,
        rows: result.rows.into_iter(),
    })
}

fn metadata(result: &QueryResult) -> Value {
    let mut metadata = Map::new();

    metadata.insert("scannedRows".to_string(), result.scanned_rows.into());
    metadata.insert("duration".to_string(), result.duration.into());

    if let Some(federation) = &result.federation {
        metadata.insert(
            "federation".to_string(),
            serde_json::to_value(federation).unwrap_or(Value::Null),
        );
    }

    Value::Object(metadata)
}

/// The messages of the stream, in order; see [`encode`].
pub struct Messages {
    header: Option<Bytes>,
    writer: Option<StreamWriter<Vec<u8>>>,
    schema: SchemaRef,
    kinds: Vec<Kind>,
    rows: std::vec::IntoIter<Vec<Value>>,
}

impl Messages {
    fn batch(&self, rows: &[Vec<Value>]) -> Result<RecordBatch> {
        // A row shorter than the columns has no value in those it lacks.
        let columns = self
            .kinds
            .iter()
            .enumerate()
            .map(|(index, kind)| {
                let cells = rows
                    .iter()
                    .map(|row| row.get(index).unwrap_or(&Value::Null));

                kind.array_of_values(cells, rows.len())
            })
            .collect();

        RecordBatch::try_new(self.schema.clone(), columns).map_err(ipc_error)
    }

    fn next_message(&mut self, writer: &mut StreamWriter<Vec<u8>>) -> Result<bool> {
        let rows = self.rows.by_ref().take(BATCH_ROWS).collect::<Vec<_>>();

        // A result without columns has no batches to say its rows in.
        if rows.is_empty() || self.kinds.is_empty() {
            writer.finish().map_err(ipc_error)?;
            return Ok(false);
        }

        writer.write(&self.batch(&rows)?).map_err(ipc_error)?;
        Ok(true)
    }
}

impl Iterator for Messages {
    type Item = Result<Bytes>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(header) = self.header.take() {
            return Some(Ok(header));
        }

        let mut writer = self.writer.take()?;

        Some(self.next_message(&mut writer).map(|more| {
            let message = Bytes::from(std::mem::take(writer.get_mut()));

            if more {
                self.writer = Some(writer);
            }

            message
        }))
    }
}
