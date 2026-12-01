// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Where in their Parquet file the documents a whole-value condition matches are: which pages of
//! the file hold one, one bit per page, and their rows while they are few. A query reads only the
//! pages that may hold a result, not the whole file.
//!
//! The bits are set as the matches are collected, straight from the row fast field. Only matches
//! inside the query's time window count: a page whose matches all lie outside it holds no result.
//! The pages are worth finding where the matches cluster, in a file whose rows are clustered by the
//! field, or where there are fewer matches than pages; elsewhere every page would hold one.

use std::{
    collections::HashSet,
    ops::{Bound, Range},
};

use anyhow::{Result, anyhow};
use tantivy::{
    DocAddress, DocId, Score, Searcher, SegmentOrdinal, SegmentReader, TantivyDocument, Term,
    collector::{Collector, DocSetCollector, SegmentCollector},
    columnar::Column,
    query::{Query, RangeQuery},
    schema::{Field, FieldType, Value},
};

use super::{IndexHandle, ROW_FIELD, ROWS_VERSION, TIMESTAMP_FIELD, conjunction};

/// A whole-value condition to find the pages of: `field = 'value'`, `field IN (...)`.
#[derive(Debug, Clone)]
pub struct PageLookup<'a> {
    pub field: &'a str,
    pub values: &'a [String],
    /// The query's time window, `start..end` in microseconds; `None` when every row of the file
    /// lies inside it.
    pub window: Option<Range<i64>>,
    /// The file's rows are clustered by `field`: its matches lie in runs of pages.
    pub clustered: bool,
}

/// One bit for each page of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageBits {
    words: Vec<u64>,
    pages: usize,
}

impl PageBits {
    /// No page of a file of `pages` pages.
    pub fn new(pages: usize) -> Self {
        Self {
            words: vec![0; pages.div_ceil(64)],
            pages,
        }
    }

    /// Pages of the file.
    pub fn len(&self) -> usize {
        self.pages
    }

    pub fn is_empty(&self) -> bool {
        self.pages == 0
    }

    pub fn contains(&self, page: usize) -> bool {
        page < self.pages && self.words[page / 64] & (1 << (page % 64)) != 0
    }

    pub fn insert(&mut self, page: usize) {
        self.words[page / 64] |= 1 << (page % 64);
    }

    /// Pages held.
    pub fn count(&self) -> usize {
        self.words
            .iter()
            .map(|word| word.count_ones() as usize)
            .sum()
    }

    fn union_with(&mut self, other: &Self) {
        for (word, other) in self.words.iter_mut().zip(&other.words) {
            *word |= other;
        }
    }
}

/// Where the matches of a whole-value condition are in their file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Matches {
    /// The pages that hold a match.
    pub pages: PageBits,
    /// The rows of the matches, smallest first; `None` when there are more than were asked for.
    pub rows: Option<Vec<u64>>,
}

impl IndexHandle {
    /// Where the documents matching `lookup` inside its window are in their file of `file_rows`
    /// rows, read in pages of `page_rows` rows; their rows too while at most `max_rows` match. One
    /// pass over the matches finds both. `None` when finding the pages would not pay: the file is
    /// not clustered by the field and the dictionary counts no fewer matches than its pages, or
    /// every page holds a match. Also `None` when there are no values, the archive has no rows
    /// (format 1), the field is not indexed by whole values in it or a match has no row in the
    /// file. Archives that keep the rows in the document store, as they were written before, read
    /// a block for each match: they answer only while at most `max_rows` match. An archive without
    /// the time fast field finds the matches of the whole file. Call it on a blocking thread, see
    /// [`Self::count_term`].
    pub fn matching_pages(
        &self,
        lookup: &PageLookup<'_>,
        file_rows: u64,
        page_rows: usize,
        max_rows: usize,
    ) -> Result<Option<Matches>> {
        if lookup.values.is_empty() || page_rows == 0 || self.format_version() < ROWS_VERSION {
            return Ok(None);
        }

        let sets = [(lookup.field.to_owned(), lookup.values.to_vec())];

        let (Some(matching), Ok(row)) = (
            self.whole_value_query(&sets),
            self.schema.get_field(ROW_FIELD),
        ) else {
            return Ok(None);
        };

        let query = match lookup
            .window
            .as_ref()
            .and_then(|window| self.time_query(window))
        {
            Some(window) => conjunction(vec![matching, window]),
            None => matching,
        };

        let pages = file_rows.div_ceil(page_rows as u64);

        // In a file not clustered by the field the matches spread over its pages: they are worth
        // finding only while fewer than the pages. The dictionary counts them without reading a
        // posting list; the window can only make them fewer.
        if !lookup.clustered
            && self
                .dictionary_matches(lookup)?
                .is_none_or(|matched| matched >= pages)
        {
            return Ok(None);
        }

        let searcher = self.searcher()?;

        let collector = PageCollector {
            file_rows,
            page_rows: page_rows as u64,
            pages: usize::try_from(pages)?,
            max_rows,
        };

        let found = match self.schema.get_field_entry(row).is_fast() {
            true => searcher
                .search(query.as_ref(), &collector)
                .map_err(|e| anyhow!("tantivy pages: {e}"))?,
            false => {
                let matched = query
                    .count(&searcher)
                    .map_err(|e| anyhow!("tantivy count: {e}"))?;

                if matched > max_rows {
                    return Ok(None);
                }

                let addresses = searcher
                    .search(query.as_ref(), &DocSetCollector)
                    .map_err(|e| anyhow!("tantivy rows: {e}"))?;

                let Some(rows) = stored_rows(&searcher, row, addresses)? else {
                    return Ok(None);
                };

                collector.of_rows(rows)
            }
        };

        // A match in every page leaves no page to skip.
        Ok(found.filter(|matches| matches.pages.count() < matches.pages.len()))
    }

    /// The documents of the file whose `lookup.field` is one of `lookup.values`, the window aside,
    /// as the dictionary counts them; `None` when the field is not indexed by whole values.
    fn dictionary_matches(&self, lookup: &PageLookup<'_>) -> Result<Option<u64>> {
        let mut matched = 0;

        for value in lookup.values {
            let Some(count) = self.count_term(lookup.field, value)? else {
                return Ok(None);
            };

            matched += count as u64;
        }

        Ok(Some(matched))
    }

    /// The documents whose time lies in `window`; `None` when the archive has no time fast field.
    fn time_query(&self, window: &Range<i64>) -> Option<Box<dyn Query>> {
        let field = self.schema.get_field(TIMESTAMP_FIELD).ok()?;
        let entry = self.schema.get_field_entry(field);

        if !entry.is_fast() || !matches!(entry.field_type(), FieldType::I64(_)) {
            return None;
        }

        Some(Box::new(RangeQuery::new(
            Bound::Included(Term::from_field_i64(field, window.start)),
            Bound::Excluded(Term::from_field_i64(field, window.end)),
        )))
    }
}

/// Collects the pages of the matches from the row fast field of each segment.
struct PageCollector {
    file_rows: u64,
    page_rows: u64,
    pages: usize,
    max_rows: usize,
}

impl PageCollector {
    /// The matches at `rows`; `None` when one lies past the file.
    fn of_rows(&self, mut rows: Vec<u64>) -> Option<Matches> {
        let mut pages = PageBits::new(self.pages);

        for row in &rows {
            if *row >= self.file_rows {
                return None;
            }

            pages.insert((row / self.page_rows) as usize);
        }

        rows.sort_unstable();

        Some(Matches {
            pages,
            rows: (rows.len() <= self.max_rows).then_some(rows),
        })
    }
}

impl Collector for PageCollector {
    type Fruit = Option<Matches>;
    type Child = SegmentPages;

    fn for_segment(
        &self,
        _segment: SegmentOrdinal,
        reader: &SegmentReader,
    ) -> tantivy::Result<SegmentPages> {
        Ok(SegmentPages {
            column: reader.fast_fields().column_opt::<u64>(ROW_FIELD)?,
            file_rows: self.file_rows,
            page_rows: self.page_rows,
            max_rows: self.max_rows,
            pages: PageBits::new(self.pages),
            rows: Some(Vec::new()),
            complete: true,
            firsts: Vec::new(),
        })
    }

    fn requires_scoring(&self) -> bool {
        false
    }

    fn merge_fruits(&self, fruits: Vec<Option<Matches>>) -> tantivy::Result<Option<Matches>> {
        let mut pages = PageBits::new(self.pages);
        let mut rows = Some(Vec::new());

        for fruit in fruits {
            let Some(fruit) = fruit else {
                return Ok(None);
            };

            pages.union_with(&fruit.pages);

            rows = match (rows, fruit.rows) {
                (Some(mut all), Some(more)) if all.len() + more.len() <= self.max_rows => {
                    all.extend(more);
                    Some(all)
                }
                _ => None,
            };
        }

        if let Some(rows) = rows.as_mut() {
            rows.sort_unstable();
        }

        Ok(Some(Matches { pages, rows }))
    }
}

/// The pages, and the first rows, of the matches in one segment.
struct SegmentPages {
    column: Option<Column<u64>>,
    file_rows: u64,
    page_rows: u64,
    max_rows: usize,
    pages: PageBits,
    rows: Option<Vec<u64>>,
    /// Every match so far has a row in the file: the pages a match without one is in are not
    /// known, and leaving them out would leave it out.
    complete: bool,
    /// The rows of the block of documents being collected.
    firsts: Vec<Option<u64>>,
}

impl SegmentCollector for SegmentPages {
    type Fruit = Option<Matches>;

    fn collect(&mut self, doc: DocId, _score: Score) {
        self.collect_block(&[doc]);
    }

    fn collect_block(&mut self, docs: &[DocId]) {
        let Some(column) = self.column.as_ref().filter(|_| self.complete) else {
            self.complete = false;
            return;
        };

        self.firsts.clear();
        self.firsts.resize(docs.len(), None);
        column.first_vals(docs, &mut self.firsts);

        for row in &self.firsts {
            let Some(row) = row.filter(|row| *row < self.file_rows) else {
                self.complete = false;
                return;
            };

            self.pages.insert((row / self.page_rows) as usize);

            self.rows = match self.rows.take() {
                Some(mut rows) if rows.len() < self.max_rows => {
                    rows.push(row);
                    Some(rows)
                }
                _ => None,
            };
        }
    }

    fn harvest(self) -> Option<Matches> {
        self.complete.then_some(Matches {
            pages: self.pages,
            rows: self.rows,
        })
    }
}

/// The rows of `addresses` kept in the document store, as archives written before keep them.
/// `None` when a document has no row.
fn stored_rows(
    searcher: &Searcher,
    row: Field,
    addresses: HashSet<DocAddress>,
) -> Result<Option<Vec<u64>>> {
    let mut rows = Vec::with_capacity(addresses.len());

    for address in addresses {
        let doc: TantivyDocument = searcher
            .doc(address)
            .map_err(|e| anyhow!("tantivy doc: {e}"))?;

        let Some(value) = doc.get_first(row).and_then(|value| value.as_u64()) else {
            return Ok(None);
        };

        rows.push(value);
    }

    Ok(Some(rows))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory, path::Path as ObjectPath};
    use tantivy::{
        Index, IndexSettings, IndexWriter,
        schema::{FAST, STORED, STRING, Schema},
    };

    use super::{
        super::{
            FORMAT_PROPERTY, OVERLONG_FIELD, PuffinDirWriter, TIMESTAMP_FIELD, TantivyArchiveOpener,
        },
        *,
    };

    /// The pages `bits` holds.
    fn pages_of(bits: &PageBits) -> Vec<usize> {
        (0..bits.len())
            .filter(|page| bits.contains(*page))
            .collect()
    }

    #[test]
    fn page_bits_hold_the_pages_put_in_them_and_merge_by_union() {
        let mut bits = PageBits::new(130);
        bits.insert(0);
        bits.insert(129);

        let mut other = PageBits::new(130);
        other.insert(64);
        bits.union_with(&other);

        assert_eq!(pages_of(&bits), vec![0, 64, 129]);
        assert!(!bits.contains(130), "past the file");
    }

    /// An archive written before the rows were a fast field keeps them in the document store; its
    /// matches still give their pages and rows, while they are few.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_rows_of_an_archive_that_stores_them_are_read_from_its_store() {
        let dir = PuffinDirWriter::new().unwrap();
        let mut schema = Schema::builder();
        let level = schema.add_text_field("level", STRING);
        let timestamp = schema.add_i64_field(TIMESTAMP_FIELD, FAST);
        let row = schema.add_u64_field(ROW_FIELD, STORED);
        schema.add_text_field(OVERLONG_FIELD, STRING);

        let index = Index::create(dir.clone(), schema.build(), IndexSettings::default()).unwrap();
        let mut writer: IndexWriter = index.writer_with_num_threads(1, 15_000_000).unwrap();

        for position in 0..12_u64 {
            let mut doc = TantivyDocument::default();
            doc.add_text(level, if position < 6 { "error" } else { "info" });
            doc.add_i64(timestamp, position as i64);
            doc.add_u64(row, position);
            writer.add_document(doc).unwrap();
        }

        writer.commit().unwrap();
        writer.wait_merging_threads().unwrap();
        drop(index);
        dir.set_property(FORMAT_PROPERTY, "4");

        let bytes = dir.to_puffin_bytes().unwrap();
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let path = ObjectPath::from("stored-rows.ttv");
        store.put(&path, bytes.clone().into()).await.unwrap();

        let handle = TantivyArchiveOpener::open_from_object_store(store, path, bytes.len() as u64)
            .await
            .unwrap();

        let found = tokio::task::spawn_blocking(move || {
            let error = ["error".to_string()];

            let lookup = PageLookup {
                field: "level",
                values: &error,
                window: None,
                clustered: true,
            };

            (
                handle.matching_pages(&lookup, 12, 4, 100).unwrap(),
                handle.matching_pages(&lookup, 12, 4, 3).unwrap(),
            )
        })
        .await
        .unwrap();

        let matches = found.0.unwrap();

        assert_eq!(pages_of(&matches.pages), vec![0, 1]);
        assert_eq!(matches.rows, Some(vec![0, 1, 2, 3, 4, 5]));
        assert_eq!(found.1, None);
    }
}
