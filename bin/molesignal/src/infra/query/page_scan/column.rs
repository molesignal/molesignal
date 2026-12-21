// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! One column of one row group: where its pages lie, what the page index says of them, and
//! reading some of them.

use std::{collections::VecDeque, ops::Range, sync::Arc};

use bytes::{Buf, Bytes, buf::Reader};
use datafusion::error::{DataFusionError, Result};
use object_store::{ObjectStore, path::Path};
use parquet::{
    basic::{Encoding, Type as PhysicalType},
    column::page::{Page, PageReader},
    errors::Result as ParquetResult,
    file::{
        metadata::{ColumnChunkMetaData, ParquetMetaData},
        page_index::{column_index::ColumnIndexMetaData, offset_index::PageLocation},
        reader::{ChunkReader, Length},
        serialized_reader::SerializedPageReader,
    },
};

use super::encoding::corrupt;

/// Encodings of data pages that [`super::encoding`] reads.
const READABLE: [Encoding; 4] = [
    Encoding::PLAIN,
    Encoding::RLE_DICTIONARY,
    Encoding::PLAIN_DICTIONARY,
    Encoding::DELTA_BINARY_PACKED,
];

/// Encodings that levels take: a column chunk lists them with those of its values.
const OF_LEVELS: [Encoding; 1] = [Encoding::RLE];

/// The flat column `column` of the row group `group` of `footer`.
pub(super) struct Column<'a> {
    chunk: &'a ColumnChunkMetaData,
    pages: &'a [PageLocation],
    index: Option<&'a ColumnIndexMetaData>,
    group_rows: usize,
}

impl<'a> Column<'a> {
    /// `None` when its pages cannot be read here: no offset index, nested or repeated values, or
    /// an encoding that is not among [`READABLE`].
    pub(super) fn new(footer: &'a ParquetMetaData, group: usize, column: usize) -> Option<Self> {
        let row_group = footer.row_groups().get(group)?;
        let chunk = row_group.columns().get(column)?;
        let descriptor = chunk.column_descr();

        let readable = chunk
            .encodings()
            .all(|encoding| READABLE.contains(&encoding) || OF_LEVELS.contains(&encoding));

        if !readable || descriptor.max_rep_level() > 0 || descriptor.max_def_level() > 1 {
            return None;
        }

        let pages = footer.offset_index()?.get(group)?.get(column)?;

        Some(Self {
            chunk,
            pages: pages.page_locations(),
            index: footer
                .column_index()
                .and_then(|index| index.get(group)?.get(column)),
            group_rows: usize::try_from(row_group.num_rows()).ok()?,
        })
    }

    pub(super) fn physical_type(&self) -> PhysicalType {
        self.chunk.column_type()
    }

    pub(super) fn compressed_bytes(&self) -> i64 {
        self.chunk.compressed_size()
    }

    /// Every data page holds dictionary codes, so the column has few enough values to be counted
    /// one by one.
    pub(super) fn only_codes(&self) -> bool {
        self.chunk
            .page_encoding_stats_mask()
            .is_some_and(|mask| mask.is_only(Encoding::RLE_DICTIONARY))
    }

    fn nullable(&self) -> bool {
        self.chunk.column_descr().max_def_level() > 0
    }

    /// The page index, and whether it proves that `page` holds a value in every row.
    pub(super) fn statistics(&self, page: usize) -> Option<(&'a ColumnIndexMetaData, bool)> {
        let index = self.index?;
        let full = !self.nullable() || index.null_count(page) == Some(0);

        Some((index, full))
    }

    /// The first row of each page that starts inside `rows` of the row group.
    pub(super) fn page_starts(&self, rows: &Range<usize>) -> impl Iterator<Item = usize> {
        self.pages
            .iter()
            .filter_map(|page| usize::try_from(page.first_row_index).ok())
            .filter(move |start| rows.contains(start))
    }

    /// The pages that hold rows of `rows`, each with its own rows, all counted in the row group.
    pub(super) fn pages_of(&self, rows: &Range<usize>) -> Vec<(usize, Range<usize>)> {
        let start = |page: usize| {
            self.pages.get(page).map_or(self.group_rows, |location| {
                usize::try_from(location.first_row_index).unwrap_or(self.group_rows)
            })
        };

        let first = self
            .pages
            .partition_point(|page| {
                usize::try_from(page.first_row_index).unwrap_or(usize::MAX) <= rows.start
            })
            .saturating_sub(1);

        (first..self.pages.len())
            .map(|page| (page, start(page)..start(page + 1)))
            .take_while(|(_, held)| held.start < rows.end)
            .filter(|(_, held)| held.end > rows.start)
            .collect()
    }

    /// Reads `pages` and the column's dictionary.
    pub(super) async fn read(
        &self,
        store: &dyn ObjectStore,
        path: &Path,
        pages: Vec<(usize, Range<usize>)>,
    ) -> Result<Pages> {
        let (chunk_start, _) = self.chunk.byte_range();
        let mut ranges: Vec<Range<u64>> = Vec::new();

        let first_data = self
            .pages
            .first()
            .and_then(|page| u64::try_from(page.offset).ok())
            .unwrap_or(chunk_start);

        if first_data > chunk_start {
            ranges.push(chunk_start..first_data);
        }

        for (page, _) in &pages {
            let location = &self.pages[*page];
            let start = u64::try_from(location.offset).unwrap_or_default();
            let end = start + u64::try_from(location.compressed_page_size).unwrap_or_default();

            match ranges.last_mut() {
                Some(last) if last.end == start => last.end = end,
                _ => ranges.push(start..end),
            }
        }

        let bytes = store
            .get_ranges(path, &ranges)
            .await
            .map_err(|error| DataFusionError::ObjectStore(Box::new(error)))?;

        let source = Arc::new(Fetched(
            ranges
                .into_iter()
                .map(|range| range.start)
                .zip(bytes)
                .collect(),
        ));

        let locations = pages
            .iter()
            .map(|(page, _)| self.pages[*page].clone())
            .collect::<Vec<_>>();

        let reader = |locations: Vec<PageLocation>| {
            SerializedPageReader::new(source.clone(), self.chunk, self.group_rows, Some(locations))
        };

        // The reader takes whatever lies before its first page for the dictionary.
        let mut data = reader(locations.clone())?;

        if locations.first().is_some_and(|first| {
            u64::try_from(first.offset).is_ok_and(|offset| offset != chunk_start)
        }) {
            data.skip_next_page()?;
        }

        let dictionary = match self.pages.first() {
            Some(first) if first_data > chunk_start => Some(reader(vec![first.clone()])?),
            _ => None,
        };

        Ok(Pages {
            pages: pages.into_iter().map(|(_, rows)| rows).collect(),
            data,
            dictionary,
            nullable: self.nullable(),
        })
    }
}

/// Pages of a column, read from the store and decompressed one at a time.
pub(super) struct Pages {
    pages: VecDeque<Range<usize>>,
    data: SerializedPageReader<Fetched>,
    dictionary: Option<SerializedPageReader<Fetched>>,
    pub(super) nullable: bool,
}

impl Pages {
    /// The next page, with its rows in the row group.
    pub(super) fn next_page(&mut self) -> Result<Option<(Range<usize>, Page)>> {
        let Some(rows) = self.pages.pop_front() else {
            return Ok(None);
        };

        let page = self
            .data
            .get_next_page()?
            .ok_or_else(|| corrupt("a page the index lists is missing"))?;

        Ok(Some((rows, page)))
    }

    /// The dictionary's plain values. It is decompressed only when asked for: a text column gives
    /// its dictionary up after the first pages.
    pub(super) fn dictionary(&mut self) -> Result<Bytes> {
        let page = match &mut self.dictionary {
            Some(reader) => reader.get_next_page()?,
            None => None,
        };

        match page {
            Some(Page::DictionaryPage { buf, .. }) => Ok(buf),
            _ => Err(corrupt("codes without a dictionary").into()),
        }
    }
}

/// Byte ranges of a file, by where each starts, in ascending order.
struct Fetched(Vec<(u64, Bytes)>);

impl Length for Fetched {
    fn len(&self) -> u64 {
        self.0
            .last()
            .map_or(0, |(start, bytes)| start + bytes.len() as u64)
    }
}

impl ChunkReader for Fetched {
    type T = Reader<Bytes>;

    fn get_read(&self, start: u64) -> ParquetResult<Self::T> {
        let holding = self.holding(start)?;
        Ok(holding.reader())
    }

    fn get_bytes(&self, start: u64, length: usize) -> ParquetResult<Bytes> {
        let holding = self.holding(start)?;

        if holding.len() < length {
            return Err(corrupt("a page runs past the bytes read for it"));
        }

        Ok(holding.slice(..length))
    }
}

impl Fetched {
    /// The bytes from `start` to the end of the range that holds it.
    fn holding(&self, start: u64) -> ParquetResult<Bytes> {
        let next = self.0.partition_point(|(begins, _)| *begins <= start);

        next.checked_sub(1)
            .and_then(|range| {
                let (begins, bytes) = &self.0[range];
                let offset = usize::try_from(start - begins).ok()?;

                (offset < bytes.len()).then(|| bytes.slice(offset..))
            })
            .ok_or_else(|| corrupt("a page outside the bytes read"))
    }
}
