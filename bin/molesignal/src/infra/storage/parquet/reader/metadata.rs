// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! A file's metadata, with its stored text columns read as text. Read from the object, or taken
//! from the footers queries keep ([`Footers`]): a query reading a few series otherwise spends most
//! of its time reading and parsing them again.

use std::sync::Arc;

use arrow::datatypes::{DataType, Field, Schema};
use kernel::{Error, Result};
use object_store::{ObjectStore, path::Path};
use parquet::{
    arrow::arrow_reader::{ArrowReaderMetadata, ArrowReaderOptions},
    file::metadata::PageIndexPolicy,
};

use super::{ObjectFileReader, read_error};
use crate::infra::{
    query::scan::footers::{self, Footers},
    storage::parquet::stored_text::read_schema,
};

/// The file's metadata read from the object, its stored text columns read as text, without the
/// UTF-8 validation a text annotation would cost (see [`stored_text`](super::super::stored_text)).
pub(super) async fn read(
    reader: &mut ObjectFileReader,
    options: ArrowReaderOptions,
) -> Result<ArrowReaderMetadata> {
    let metadata = ArrowReaderMetadata::load_async(reader, options.clone())
        .await
        .map_err(|e| read_error("parquet metadata", e))?;

    text_columns(metadata, options)
}

/// The file's metadata from `footers`, read from the object and kept there on a miss. The page
/// index is read when `options` asks for it; an entry kept without one gets it added.
pub(super) async fn cached(
    footers: &Footers,
    store: &dyn ObjectStore,
    location: &Path,
    size: u64,
    options: ArrowReaderOptions,
) -> Result<ArrowReaderMetadata> {
    let object = footers::object(location.clone(), size);

    let page_index = if options.column_index_policy() != PageIndexPolicy::Skip
        || options.offset_index_policy() != PageIndexPolicy::Skip
    {
        PageIndexPolicy::Optional
    } else {
        PageIndexPolicy::Skip
    };

    let metadata = footers
        .read(store, &object, page_index)
        .await
        .map_err(|e| Error::internal(format!("parquet metadata: {e}")))?;

    let plain = ArrowReaderMetadata::try_new(metadata, options.clone())
        .map_err(|e| Error::internal(format!("parquet metadata: {e}")))?;

    text_columns(plain, options)
}

/// `metadata` with the text columns named in `columns` read as dictionaries of their bytes.
pub(super) fn with_dictionaries(
    metadata: ArrowReaderMetadata,
    options: ArrowReaderOptions,
    columns: &[&str],
) -> Result<ArrowReaderMetadata> {
    let schema = metadata.schema();

    if !schema
        .fields()
        .iter()
        .any(|field| is_dictionary_text(field, columns))
    {
        return Ok(metadata);
    }

    let fields = schema
        .fields()
        .iter()
        .map(|field| {
            let mut field = field.as_ref().clone();

            if is_dictionary_text(&field, columns) {
                // Keys over the stored bytes: the reader builds the dictionary of what the file
                // stores, plain byte arrays (see `stored_text`).
                let keyed =
                    DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Binary));
                field = field.with_data_type(keyed);
            }

            field
        })
        .collect::<Vec<Field>>();

    let schema = Arc::new(Schema::new_with_metadata(fields, schema.metadata().clone()));

    ArrowReaderMetadata::try_new(metadata.metadata().clone(), options.with_schema(schema))
        .map_err(|e| Error::internal(format!("parquet dictionary columns: {e}")))
}

fn is_dictionary_text(field: &Field, columns: &[&str]) -> bool {
    field.data_type() == &DataType::Utf8 && columns.contains(&field.name().as_str())
}

/// `plain` with its stored text columns read as text.
fn text_columns(
    plain: ArrowReaderMetadata,
    options: ArrowReaderOptions,
) -> Result<ArrowReaderMetadata> {
    match read_schema(plain.schema()) {
        Some(schema) => {
            ArrowReaderMetadata::try_new(plain.metadata().clone(), options.with_schema(schema))
                .map_err(|e| Error::internal(format!("parquet text columns: {e}")))
        }
        None => Ok(plain),
    }
}
