// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! The record batches of a running query as an Arrow IPC stream, each one written as it comes out
//! of the engine. A column's type follows from its Arrow type ([`Kind::of`]); a masked column goes
//! as JSON, since masking may change what kind of value it holds.

use std::{collections::HashMap, sync::Arc, time::Instant};

use arrow::{
    array::RecordBatch,
    datatypes::{Schema, SchemaRef},
    ipc::writer::StreamWriter,
};
use bytes::Bytes;
use domain::masking::ResultMasks;
use futures::{StreamExt, stream::BoxStream};
use kernel::{Error, Result};
use serde_json::{Value, json};

use super::{QUERY_METADATA, ipc_error, kind::Kind, stats};
use crate::infra::query::batches::{BatchStream, QueryBatches};

/// What is known once every batch has been written.
#[derive(Debug, Clone, Copy)]
pub struct Finished {
    pub returned_rows: u64,
    pub scanned_rows: u64,
    pub duration: u64,
}

/// The query's batches as the messages of an Arrow IPC stream: the schema, each batch the engine
/// produces, a batch of no rows whose custom metadata holds `scannedRows` and `duration`, and the end
/// of the stream. `on_finish` is called when the end is written, not when the stream is cut short.
///
/// The first batch is waited for here: a query that fails as it starts answers with its error
/// rather than with a stream cut short.
pub async fn encode_batches(
    mut query: QueryBatches,
    masks: Option<Arc<dyn ResultMasks>>,
    started: Instant,
    on_finish: impl FnOnce(Finished) + Send + 'static,
) -> Result<BoxStream<'static, Result<Bytes>>> {
    let first = query.batches.next().await.transpose()?;
    let schema = first
        .as_ref()
        .map_or_else(|| query.schema.clone(), RecordBatch::schema);
    let wire = Wire::new(&schema, masks.as_deref(), query.scanned_rows);

    let mut writer = StreamWriter::try_new(Vec::new(), &wire.schema).map_err(ipc_error)?;
    let header = Bytes::from(std::mem::take(writer.get_mut()));

    let state = Encoder {
        header: Some(header),
        writer: Some(writer),
        wire,
        masks,
        batches: query.batches,
        pending: first,
        returned_rows: 0,
        scanned_rows: query.scanned_rows,
        started,
        on_finish: Some(Box::new(on_finish)),
    };

    Ok(futures::stream::unfold(state, |mut state| async move {
        state.next().await.map(|message| (message, state))
    })
    .boxed())
}

/// The columns as the stream sends them.
struct Wire {
    schema: SchemaRef,
    kinds: Vec<Kind>,
}

impl Wire {
    fn new(source: &Schema, masks: Option<&dyn ResultMasks>, scanned_rows: u64) -> Self {
        let kinds = source
            .fields()
            .iter()
            .enumerate()
            .map(|(index, field)| match masks {
                Some(masks) if masks.masks(index) => Kind::Json,
                _ => Kind::of(field.data_type()),
            })
            .collect::<Vec<_>>();
        let fields = source
            .fields()
            .iter()
            .zip(&kinds)
            .map(|(field, kind)| kind.field(field.name()))
            .collect::<Vec<_>>();
        let metadata = json!({ "scannedRows": scanned_rows }).to_string();

        Self {
            schema: Arc::new(
                Schema::new(fields)
                    .with_metadata(HashMap::from([(QUERY_METADATA.to_string(), metadata)])),
            ),
            kinds,
        }
    }

    fn batch(&self, batch: &RecordBatch, masks: Option<&dyn ResultMasks>) -> Result<RecordBatch> {
        if batch.num_columns() != self.kinds.len() {
            return Err(Error::internal(format!(
                "a record batch of {} columns in a stream of {}",
                batch.num_columns(),
                self.kinds.len()
            )));
        }

        let columns = batch
            .columns()
            .iter()
            .zip(&self.kinds)
            .enumerate()
            .map(|(index, (column, kind))| match masks {
                Some(masks) if masks.masks(index) => kind
                    .array_of_column(column, Some(&|value: &mut Value| masks.mask(index, value))),
                _ => kind.array_of_column(column, None),
            })
            .collect::<Result<Vec<_>>>()?;

        RecordBatch::try_new(self.schema.clone(), columns).map_err(ipc_error)
    }
}

struct Encoder {
    header: Option<Bytes>,
    /// `None` once the stream has ended, or failed.
    writer: Option<StreamWriter<Vec<u8>>>,
    wire: Wire,
    masks: Option<Arc<dyn ResultMasks>>,
    batches: BatchStream,
    /// The first batch, taken to learn the columns before the schema was written.
    pending: Option<RecordBatch>,
    returned_rows: u64,
    scanned_rows: u64,
    started: Instant,
    on_finish: Option<Box<dyn FnOnce(Finished) + Send>>,
}

impl Encoder {
    async fn next(&mut self) -> Option<Result<Bytes>> {
        if let Some(header) = self.header.take() {
            return Some(Ok(header));
        }

        self.writer.as_ref()?;

        loop {
            let batch = match self.pending.take() {
                Some(batch) => batch,
                None => match self.batches.next().await {
                    Some(Ok(batch)) => batch,
                    Some(Err(error)) => return Some(self.fail(error)),
                    None => return Some(self.finish()),
                },
            };

            if batch.num_rows() == 0 {
                continue;
            }

            self.returned_rows += batch.num_rows() as u64;

            return Some(match self.write(&batch) {
                Ok(message) => Ok(message),
                Err(error) => self.fail(error),
            });
        }
    }

    fn write(&mut self, batch: &RecordBatch) -> Result<Bytes> {
        let batch = self.wire.batch(batch, self.masks.as_deref())?;
        let writer = self.writer.as_mut().expect("checked by next");

        writer.write(&batch).map_err(ipc_error)?;
        Ok(Bytes::from(std::mem::take(writer.get_mut())))
    }

    fn fail(&mut self, error: Error) -> Result<Bytes> {
        self.writer = None;
        Err(error)
    }

    fn finish(&mut self) -> Result<Bytes> {
        let mut writer = self.writer.take().expect("checked by next");
        let duration = self.started.elapsed().as_micros() as u64;
        let stats = json!({ "scannedRows": self.scanned_rows, "duration": duration });

        writer
            .get_mut()
            .extend_from_slice(&stats::message(&self.wire.schema, &stats)?);
        writer.finish().map_err(ipc_error)?;

        if let Some(on_finish) = self.on_finish.take() {
            on_finish(Finished {
                returned_rows: self.returned_rows,
                scanned_rows: self.scanned_rows,
                duration,
            });
        }

        Ok(Bytes::from(std::mem::take(writer.get_mut())))
    }
}
