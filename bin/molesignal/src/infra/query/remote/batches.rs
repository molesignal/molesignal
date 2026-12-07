// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! A SQL query a querier answers with record batches (`query.v1.QueryExecutionService/
//! ExecuteBatches`): the querier writes each batch its engine produces as Arrow IPC, the node that
//! asked reads it back. The batches keep every Arrow type on the way; turning them into what a
//! browser reads is left to the node that answers the browser.
//!
//! Each batch is written on its own, with the dictionaries it needs, so a batch too large for one
//! gRPC message is split in halves until its parts fit. A query is tried on another querier only
//! while none of its batches has arrived.

use std::sync::Arc;

use arrow::{
    array::RecordBatch,
    buffer::Buffer,
    ipc::{
        convert::try_schema_from_ipc_buffer,
        reader::StreamDecoder,
        writer::{
            DictionaryTracker, EncodedData, IpcDataGenerator, IpcWriteContext, IpcWriteOptions,
            StreamWriter, write_message,
        },
    },
};
use domain::query::QueryRequest;
use futures::{Stream, StreamExt, stream};
use kernel::{Error, Result};
use protocol::query::v1::{
    ExecuteBatchesRequest, ExecuteBatchesResponse,
    query_execution_service_client::QueryExecutionServiceClient,
};
use tonic::{Code, Status, Streaming};

use super::{MAX_ATTEMPTS, RemoteQueryClient, affinity};
use crate::infra::{
    cluster::grpc_status::status_to_error,
    query::batches::{BatchStream, QueryBatches},
};

/// Room left in a gRPC message for what surrounds the Arrow bytes.
const MESSAGE_OVERHEAD: usize = 64 * 1024;

/// The responses that carry `query`, each at most `max_message_bytes` unless one row alone is
/// larger.
pub(crate) fn responses(
    query: QueryBatches,
    max_message_bytes: usize,
) -> Result<impl Stream<Item = Result<ExecuteBatchesResponse>> + Send> {
    let mut schema = StreamWriter::try_new(Vec::new(), &query.schema).map_err(ipc_error)?;
    let first = ExecuteBatchesResponse {
        arrow_ipc: std::mem::take(schema.get_mut()).into(),
        scanned_rows: query.scanned_rows,
    };
    let limit = max_message_bytes.saturating_sub(MESSAGE_OVERHEAD).max(1);

    // An empty batch says nothing, and a message without a body is only read once the next one
    // arrives.
    let batches = query.batches.flat_map(move |batch| {
        let messages = batch.and_then(|batch| match batch.num_rows() {
            0 => Ok(Vec::new()),
            _ => messages(&batch, limit),
        });

        stream::iter(match messages {
            Ok(messages) => messages
                .into_iter()
                .map(|arrow_ipc| {
                    Ok(ExecuteBatchesResponse {
                        arrow_ipc: arrow_ipc.into(),
                        scanned_rows: 0,
                    })
                })
                .collect::<Vec<_>>(),
            Err(error) => vec![Err(error)],
        })
    });

    Ok(stream::once(async move { Ok(first) }).chain(batches))
}

/// `batch` as framed IPC messages, a batch split in halves until each part is at most `limit`.
fn messages(batch: &RecordBatch, limit: usize) -> Result<Vec<Vec<u8>>> {
    let options = IpcWriteOptions::default();
    let generator = IpcDataGenerator::default();
    let mut dictionary_ids = DictionaryTracker::new(false);

    // A dictionary's id is given when the schema is written; the reader has the same ones.
    generator.schema_to_bytes_with_dictionary_tracker(
        &batch.schema(),
        &mut dictionary_ids,
        &options,
    );

    let (dictionaries, encoded) = generator
        .encode(
            batch,
            &mut dictionary_ids,
            &options,
            &mut IpcWriteContext::default(),
        )
        .map_err(ipc_error)?;

    let size = dictionaries
        .iter()
        .chain([&encoded])
        .map(|data| data.ipc_message.len() + data.arrow_data.len())
        .sum::<usize>();

    if size > limit && batch.num_rows() > 1 {
        let half = batch.num_rows() / 2;
        let mut parts = messages(&batch.slice(0, half), limit)?;

        parts.extend(messages(
            &batch.slice(half, batch.num_rows() - half),
            limit,
        )?);
        return Ok(parts);
    }

    let mut framed = Vec::with_capacity(size + 64);

    for data in dictionaries.into_iter().chain([encoded]) {
        frame(&mut framed, data, &options)?;
    }

    Ok(vec![framed])
}

fn frame(out: &mut Vec<u8>, data: EncodedData, options: &IpcWriteOptions) -> Result<()> {
    write_message(out, data, options)
        .map(|_| ())
        .map_err(ipc_error)
}

impl RemoteQueryClient {
    /// Runs `req` on a querier and hands its batches over as they arrive.
    pub(super) async fn call_batches(&self, req: &QueryRequest) -> Result<QueryBatches> {
        let peers = self.candidates(affinity(req).as_deref()).await;

        if peers.is_empty() {
            return Err(Error::unavailable("no querier node is available"));
        }

        let message = ExecuteBatchesRequest {
            request: serde_json::to_vec(req)
                .map_err(|error| Error::internal(format!("encode query: {error}")))?
                .into(),
        };

        let mut unreachable = String::new();

        for peer in peers.into_iter().take(MAX_ATTEMPTS) {
            match self.open(&peer.advertise_addr, message.clone()).await {
                Ok(answer) => return Ok(answer),
                // The querier ran nothing of it: try the next one.
                Err(status) if status.code() == Code::Unavailable => {
                    self.channels.lock().remove(&peer.advertise_addr);
                    tracing::warn!(
                        node_id = %peer.node_id,
                        reason = status.message(),
                        "querier node unreachable; trying the next one"
                    );
                    unreachable = status.message().to_owned();
                }
                Err(status) => return Err(status_to_error(status)),
            }
        }

        Err(Error::unavailable(format!(
            "no querier node could run the query: {unreachable}"
        )))
    }

    /// Starts the query on the querier at `addr` and reads its schema.
    async fn open(
        &self,
        addr: &str,
        message: ExecuteBatchesRequest,
    ) -> std::result::Result<QueryBatches, Status> {
        let mut client = QueryExecutionServiceClient::new(self.channel(addr).await?)
            .max_decoding_message_size(self.max_message_bytes)
            .max_encoding_message_size(self.max_message_bytes);

        let request = self.request(message);

        let mut responses = signals::grpc_trace::call(
            request,
            "query.v1.QueryExecutionService",
            "ExecuteBatches",
            signals::grpc_trace::GrpcTarget::Internal,
            |request| client.execute_batches(request),
        )
        .await?
        .into_inner();

        let first = responses
            .message()
            .await?
            .ok_or_else(|| Status::internal("querier ended the query without its schema"))?;

        // The decoder takes the schema message too, but settles a message without a body only
        // when more bytes arrive: the schema is read from it here.
        let schema = try_schema_from_ipc_buffer(&first.arrow_ipc)
            .map_err(|error| Status::internal(format!("querier's schema: {error}")))?;
        let mut decoder = Decoder::new();

        decoder
            .feed(first.arrow_ipc)
            .map_err(|error| Status::internal(error.to_string()))?;

        Ok(QueryBatches {
            schema: Arc::new(schema),
            batches: batches(responses, decoder),
            scanned_rows: first.scanned_rows,
        })
    }
}

/// The batches in the responses still to come.
fn batches(responses: Streaming<ExecuteBatchesResponse>, decoder: Decoder) -> BatchStream {
    Box::pin(
        stream::unfold(
            (responses, decoder, Vec::<RecordBatch>::new()),
            |(mut responses, mut decoder, mut ready)| async move {
                loop {
                    if !ready.is_empty() {
                        let batch = ready.remove(0);
                        return Some((Ok(batch), (responses, decoder, ready)));
                    }

                    match responses.message().await {
                        Ok(Some(response)) => match decoder.feed(response.arrow_ipc) {
                            Ok(batches) => ready = batches,
                            Err(error) => return Some((Err(error), (responses, decoder, ready))),
                        },
                        Ok(None) => return None,
                        Err(status) => {
                            return Some((
                                Err(status_to_error(status)),
                                (responses, decoder, ready),
                            ));
                        }
                    }
                }
            },
        )
        // Nothing comes after an error.
        .scan(false, |failed, item| {
            let stop = *failed;
            *failed = item.is_err();
            futures::future::ready((!stop).then_some(item))
        }),
    )
}

/// Reads the Arrow IPC stream the responses carry.
struct Decoder(StreamDecoder);

impl Decoder {
    fn new() -> Self {
        Self(StreamDecoder::new())
    }

    /// The batches in `bytes`, which hold whole messages.
    fn feed(&mut self, bytes: bytes::Bytes) -> Result<Vec<RecordBatch>> {
        let mut buffer = Buffer::from(bytes);
        let mut batches = Vec::new();

        while !buffer.is_empty() {
            let before = buffer.len();

            match self.0.decode(&mut buffer).map_err(read_error)? {
                Some(batch) => batches.push(batch),
                None if buffer.len() == before => {
                    return Err(Error::internal("querier's Arrow IPC message is cut short"));
                }
                None => {}
            }
        }

        Ok(batches)
    }
}

fn ipc_error(error: arrow::error::ArrowError) -> Error {
    Error::internal(format!(
        "query batches cannot be written as Arrow IPC: {error}"
    ))
}

fn read_error(error: arrow::error::ArrowError) -> Error {
    Error::internal(format!("querier's Arrow IPC cannot be read: {error}"))
}
