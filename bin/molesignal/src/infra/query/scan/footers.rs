// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Parquet footers, with their page indexes, read once and kept for every later query that opens
//! the same file. Data objects are immutable, so an entry never goes stale: it is keyed by the
//! object key and the size the catalog records, with no modification time.
//!
//! One cache serves every reader of a query's files. A SQL scan opens its files through
//! [`Footers::reader_factory`]; cutting a scan into pieces, counting on pages, finding the first
//! rows and PromQL's sample reads take footers with [`Footers::read`]. Whichever opens a file
//! first, the others find its footer here.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use datafusion::{
    datasource::physical_plan::parquet::{
        CachedParquetFileReaderFactory, ParquetFileReaderFactory, metadata::DFParquetMetadata,
    },
    error::Result,
    execution::cache::{
        cache_manager::{CachedFileMetadataEntry, FileMetadataCache},
        default_cache::DefaultCache,
    },
};
use object_store::{ObjectMeta, ObjectStore, path::Path};
use parquet::file::metadata::{PageIndexPolicy, ParquetMetaData};

/// Bytes read with the first request to each file: the Thrift footer and the page index that
/// precedes it usually fit, so opening a file costs one request instead of two or three.
pub const FOOTER_READ_BYTES: usize = 512 * 1024;

/// The footers of the files queries read (`[cache.parquet_metadata]`).
#[derive(Clone)]
pub struct Footers {
    cache: Arc<FileMetadataCache>,
}

impl std::fmt::Debug for Footers {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Footers")
            .field("files", &self.cache.len())
            .field("max_bytes", &self.cache.cache_limit())
            .finish()
    }
}

impl Footers {
    /// Footers kept up to `max_bytes`; `None` when it is 0 (each read then reads its footer).
    pub fn sized(max_bytes: u64) -> Option<Self> {
        let limit = usize::try_from(max_bytes).unwrap_or(usize::MAX);

        (limit > 0).then(|| {
            let cache = DefaultCache::<Path, CachedFileMetadataEntry>::new(limit)
                .with_name("parquet_metadata");

            Self {
                cache: Arc::new(cache),
            }
        })
    }

    /// The footer of `object`, kept here when it was read. Its page index is read with it unless
    /// `page_index` skips it; a footer kept without one gets it added when asked.
    pub async fn read(
        &self,
        store: &dyn ObjectStore,
        object: &ObjectMeta,
        page_index: PageIndexPolicy,
    ) -> Result<Arc<ParquetMetaData>> {
        DFParquetMetadata::new(store, object)
            .with_file_metadata_cache(Some(self.cache.clone()))
            .with_metadata_size_hint(Some(FOOTER_READ_BYTES))
            .with_page_index_policy(Some(page_index))
            .fetch_metadata()
            .await
    }

    /// What is kept for the object at `location`.
    #[cfg(test)]
    pub(crate) fn kept(&self, location: &Path) -> Option<CachedFileMetadataEntry> {
        self.cache.get(location)
    }

    /// Opens the files of a SQL scan over `store`, taking their footers from here.
    pub fn reader_factory(&self, store: Arc<dyn ObjectStore>) -> Arc<dyn ParquetFileReaderFactory> {
        Arc::new(CachedParquetFileReaderFactory::new(
            store,
            self.cache.clone(),
        ))
    }
}

/// The object at `location`, of the `size` the catalog records, as footers are kept for it.
pub fn object(location: Path, size: u64) -> ObjectMeta {
    ObjectMeta {
        location,
        last_modified: DateTime::<Utc>::UNIX_EPOCH,
        size,
        e_tag: None,
        version: None,
    }
}
