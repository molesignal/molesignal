// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Reading chosen rows of a file: the caller knows which rows it wants, from an index kept beside
//! the file, so no statistics are asked and only the pages holding those rows are decoded.

use std::sync::Arc;

use arrow::array::RecordBatch;
use futures::{StreamExt, stream::BoxStream};
use kernel::{Error, Result};
use object_store::{ObjectStore, path::Path};
use parquet::{
    arrow::{
        ParquetRecordBatchStreamBuilder, ProjectionMask,
        arrow_reader::{ArrowReaderMetadata, ArrowReaderOptions, RowSelection},
    },
    file::metadata::PageIndexPolicy,
};

use super::{ObjectFileReader, ParquetReader, metadata, read_error};

/// Rows of a batch: what a reader decodes at a time, two number columns of which stay in the
/// processor's cache.
const BATCH_ROWS: usize = 8 * 1024;

impl ParquetReader {
    /// The `columns` of the `rows` of one file, in file order; a column the file lacks is left
    /// out. `size_bytes` is the object's size, as the catalog records it.
    pub async fn stream_rows_from_store(
        &self,
        store: Arc<dyn ObjectStore>,
        object_key: &str,
        size_bytes: u64,
        columns: &[&str],
        rows: RowSelection,
    ) -> Result<BoxStream<'static, Result<RecordBatch>>> {
        let location = Path::from(object_key);
        let metadata = self.indexed_metadata(&store, &location, size_bytes).await?;
        let reader = ObjectFileReader::new(store.clone(), location, size_bytes);
        let builder = ParquetRecordBatchStreamBuilder::new_with_metadata(reader, metadata);
        let projection = ProjectionMask::columns(builder.parquet_schema(), columns.iter().copied());

        let stream = builder
            .with_projection(projection)
            .with_row_selection(rows)
            .with_batch_size(BATCH_ROWS)
            .build()
            .map_err(|error| Error::internal(format!("parquet rows stream: {error}")))?;

        Ok(stream
            .map(|batch| batch.map_err(|error| read_error("parquet rows read", error)))
            .boxed())
    }

    /// The metadata of a file with its page index, from the footers kept when there are any.
    pub(super) async fn indexed_metadata(
        &self,
        store: &Arc<dyn ObjectStore>,
        location: &Path,
        size_bytes: u64,
    ) -> Result<ArrowReaderMetadata> {
        let options = ArrowReaderOptions::new().with_page_index_policy(PageIndexPolicy::Optional);

        match &self.footers {
            Some(footers) => {
                metadata::cached(footers, store.as_ref(), location, size_bytes, options).await
            }
            None => {
                let mut reader = ObjectFileReader::new(store.clone(), location.clone(), size_bytes);
                metadata::read(&mut reader, options).await
            }
        }
    }
}
