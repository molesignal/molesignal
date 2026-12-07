// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! The last message before the end of a stream of record batches: a batch of no rows whose custom
//! metadata (`Message.custom_metadata` in the Arrow format) holds what is known of the query only
//! once it has run. An Arrow reader that does not look for it reads one more empty batch.
//!
//! `arrow::ipc` writes no custom metadata on a record batch, so the message is the one it writes for
//! an empty batch of the stream's schema, built again with the metadata added.

use arrow::{
    array::RecordBatch,
    datatypes::SchemaRef,
    ipc::{
        KeyValueBuilder, MessageBuilder, MessageHeader, MetadataVersion, RecordBatchBuilder,
        root_as_message,
        writer::{
            DictionaryTracker, EncodedData, IpcDataGenerator, IpcWriteContext, IpcWriteOptions,
            write_message,
        },
    },
};
use flatbuffers::FlatBufferBuilder;
use kernel::{Error, Result};
use serde_json::Value;

use super::{QUERY_METADATA, ipc_error};

/// The message, framed as the stream frames every message.
pub(super) fn message(schema: &SchemaRef, stats: &Value) -> Result<Vec<u8>> {
    let options = IpcWriteOptions::default();
    let (_, empty) = IpcDataGenerator::default()
        .encode(
            &RecordBatch::new_empty(schema.clone()),
            &mut DictionaryTracker::new(false),
            &options,
            &mut IpcWriteContext::default(),
        )
        .map_err(ipc_error)?;

    let written = root_as_message(&empty.ipc_message)
        .map_err(|error| Error::internal(format!("empty Arrow batch cannot be read: {error}")))?;
    let batch = written
        .header_as_record_batch()
        .ok_or_else(|| Error::internal("empty Arrow batch has no record batch header"))?;

    let mut builder = FlatBufferBuilder::new();
    let nodes = batch
        .nodes()
        .map(|nodes| nodes.iter().copied().collect::<Vec<_>>())
        .unwrap_or_default();
    let buffers = batch
        .buffers()
        .map(|buffers| buffers.iter().copied().collect::<Vec<_>>())
        .unwrap_or_default();
    let nodes = builder.create_vector(&nodes);
    let buffers = builder.create_vector(&buffers);
    let key = builder.create_string(QUERY_METADATA);
    let value = builder.create_string(&stats.to_string());

    let entry = {
        let mut entry = KeyValueBuilder::new(&mut builder);

        entry.add_key(key);
        entry.add_value(value);
        entry.finish()
    };

    let metadata = builder.create_vector(&[entry]);

    let header = {
        let mut header = RecordBatchBuilder::new(&mut builder);

        header.add_length(0);
        header.add_nodes(nodes);
        header.add_buffers(buffers);
        header.finish()
    };

    let mut message = MessageBuilder::new(&mut builder);

    message.add_version(MetadataVersion::V5);
    message.add_header_type(MessageHeader::RecordBatch);
    message.add_header(header.as_union_value());
    message.add_bodyLength(written.bodyLength());
    message.add_custom_metadata(metadata);

    let message = message.finish();

    builder.finish(message, None);

    let mut framed = Vec::new();

    write_message(
        &mut framed,
        EncodedData {
            ipc_message: builder.finished_data().to_vec(),
            arrow_data: empty.arrow_data,
        },
        &options,
    )
    .map_err(ipc_error)?;

    Ok(framed)
}
