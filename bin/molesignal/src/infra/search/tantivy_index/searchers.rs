// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Searchers kept open across queries.
//!
//! Opening an archive for a search parses its metadata and every segment's file directory, and
//! looking a value up then reads the dictionary of its field whole: small for a service name,
//! hundreds of kilobytes for a trace ID. A query does both for each file it looks at, often twice.
//!
//! An open searcher holds the dictionaries it has read, so a handle does not keep one itself: this
//! cache does, for all archives together, up to a limit on those bytes. Archives are immutable, so
//! a kept searcher never goes stale; the least used make room for others.

use std::{ops::Deref, sync::Arc, time::Duration};

use anyhow::{Result, anyhow};
use index_format::puffin_directory::PuffinDirReader;
use moka::sync::Cache;
use tantivy::{Index, IndexReader, ReloadPolicy, Searcher};

/// What an open searcher takes besides the dictionaries it has read: its segments' file
/// directories and metadata.
const SEARCHER_BYTES: u64 = 16 * 1024;

/// One searcher may take at most this part of the cache, so that an archive with large
/// dictionaries does not push out all others.
const LARGEST_SHARE: u64 = 8;

/// How long a searcher nobody uses is kept.
const IDLE: Duration = Duration::from_secs(600);

#[derive(Clone)]
struct Kept {
    searcher: Searcher,
    bytes: u64,
}

/// See the module documentation. Clones share their searchers.
#[derive(Clone)]
pub struct SearcherCache {
    searchers: Cache<Arc<str>, Kept>,
    largest: u64,
}

impl SearcherCache {
    /// A cache of at most `max_bytes`; `None` for 0, which turns it off.
    pub fn new(max_bytes: u64) -> Option<Self> {
        if max_bytes == 0 {
            return None;
        }

        let searchers = Cache::builder()
            .max_capacity(max_bytes)
            .weigher(|_: &Arc<str>, kept: &Kept| u32::try_from(kept.bytes).unwrap_or(u32::MAX))
            .time_to_idle(IDLE)
            .build();

        Some(Self {
            searchers,
            largest: max_bytes / LARGEST_SHARE,
        })
    }
}

/// Where the searchers of one archive come from.
pub(super) struct Searchers {
    kept: Option<(SearcherCache, Arc<str>)>,
}

impl Searchers {
    /// Opens a searcher each time: for a handle that itself serves a single use.
    pub(super) fn unshared() -> Self {
        Self { kept: None }
    }

    /// Keeps the searcher of `archive` in `cache`.
    pub(super) fn shared(cache: Option<SearcherCache>, archive: &str) -> Self {
        Self {
            kept: cache.map(|cache| (cache, archive.into())),
        }
    }

    pub(super) fn get<'a>(
        &'a self,
        index: &Index,
        directory: &'a PuffinDirReader,
    ) -> Result<OpenSearcher<'a>> {
        let kept = self
            .kept
            .as_ref()
            .and_then(|(cache, archive)| cache.searchers.get(archive));

        let read = directory.dictionary_bytes();

        let (searcher, known) = match kept {
            Some(kept) => (kept.searcher, kept.bytes),
            None => (open(index)?, 0),
        };

        Ok(OpenSearcher {
            searcher,
            known,
            read,
            directory,
            source: self,
        })
    }
}

fn open(index: &Index) -> Result<Searcher> {
    let reader: IndexReader = index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()
        .map_err(|e| anyhow!("tantivy reader: {e}"))?;

    Ok(reader.searcher())
}

/// A searcher in use. Once done with, it is kept with the dictionaries read meanwhile counted.
pub(super) struct OpenSearcher<'a> {
    searcher: Searcher,
    /// What the cache counts it as; 0 when it is new.
    known: u64,
    /// The directory's dictionary bytes when the use began.
    read: u64,
    directory: &'a PuffinDirReader,
    source: &'a Searchers,
}

impl Deref for OpenSearcher<'_> {
    type Target = Searcher;

    fn deref(&self) -> &Searcher {
        &self.searcher
    }
}

impl Drop for OpenSearcher<'_> {
    fn drop(&mut self) {
        let Some((cache, archive)) = &self.source.kept else {
            return;
        };

        // Another use of the archive at the same time may count here too: too much rather than
        // too little.
        let read = self.directory.dictionary_bytes().saturating_sub(self.read);
        let bytes = self.known.max(SEARCHER_BYTES).saturating_add(read);

        if bytes == self.known {
            return;
        }

        if bytes > cache.largest {
            cache.searchers.invalidate(archive);
            return;
        }

        cache.searchers.insert(
            archive.clone(),
            Kept {
                searcher: self.searcher.clone(),
                bytes,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory, path::Path as ObjectPath};
    use tantivy::{
        Term, doc,
        query::{Query, TermQuery},
        schema::{IndexRecordOption, STRING, Schema},
    };

    use super::*;

    /// An archive of 2,000 rows, each with its own `id`.
    async fn archive(name: &str) -> (Index, PuffinDirReader) {
        use index_format::puffin_directory::PuffinDirWriter;

        let directory = PuffinDirWriter::new().unwrap();
        let mut schema = Schema::builder();
        let id = schema.add_text_field("id", STRING);

        let index = Index::create(
            directory.clone(),
            schema.build(),
            tantivy::IndexSettings::default(),
        )
        .unwrap();

        let mut writer = index.writer_with_num_threads(1, 15_000_000).unwrap();

        for row in 0..2_000 {
            writer
                .add_document(doc!(id => format!("{row:032x}")))
                .unwrap();
        }

        writer.commit().unwrap();
        writer.wait_merging_threads().unwrap();

        let bytes = directory.to_puffin_bytes().unwrap();
        let size = bytes.len() as u64;
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let location = ObjectPath::from(name);
        store.put(&location, bytes.into()).await.unwrap();

        let directory = PuffinDirReader::from_object_store(store, location, size)
            .await
            .unwrap();

        (Index::open(directory.clone()).unwrap(), directory)
    }

    fn found(index: &Index, searcher: &Searcher, row: usize) -> usize {
        let id = index.schema().get_field("id").unwrap();
        let term = Term::from_field_text(id, &format!("{row:032x}"));

        TermQuery::new(term, IndexRecordOption::Basic)
            .count(searcher)
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_kept_searcher_reads_each_dictionary_once() {
        let (index, directory) = archive("one").await;

        tokio::task::spawn_blocking(move || {
            let cache = SearcherCache::new(8 << 20).unwrap();
            let shared = Searchers::shared(Some(cache.clone()), "one");

            assert_eq!(
                found(&index, &shared.get(&index, &directory).unwrap(), 7),
                1
            );
            let read = directory.dictionary_bytes();
            assert!(read > 0);

            assert_eq!(
                found(&index, &shared.get(&index, &directory).unwrap(), 8),
                1
            );
            assert_eq!(directory.dictionary_bytes(), read);

            let kept = cache.searchers.get("one").unwrap();
            assert_eq!(kept.bytes, SEARCHER_BYTES + read);

            let unshared = Searchers::unshared();
            assert_eq!(
                found(&index, &unshared.get(&index, &directory).unwrap(), 9),
                1
            );
            assert_eq!(directory.dictionary_bytes(), read * 2);
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_searcher_too_large_for_its_share_is_not_kept() {
        assert!(SearcherCache::new(0).is_none());
        let (index, directory) = archive("large").await;

        tokio::task::spawn_blocking(move || {
            // Room for the footers opening reads, not for the dictionary.
            let room = SEARCHER_BYTES + 512;
            let cache = SearcherCache::new(room * LARGEST_SHARE).unwrap();
            let shared = Searchers::shared(Some(cache.clone()), "large");

            drop(shared.get(&index, &directory).unwrap());
            assert!(cache.searchers.get("large").is_some());

            assert_eq!(
                found(&index, &shared.get(&index, &directory).unwrap(), 7),
                1
            );
            assert!(cache.searchers.get("large").is_none());
        })
        .await
        .unwrap();
    }
}
