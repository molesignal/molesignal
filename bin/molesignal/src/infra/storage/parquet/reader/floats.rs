// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Reading chosen rows of one float column straight from its pages.
//!
//! The Arrow reader gives every page a buffer of its own to decompress into and every batch new
//! arrays, each too large for an allocator's thread cache: reading a day of a metric's values
//! spent more on the allocator than on the values. Here the pages of a read are decompressed one
//! after another into one buffer, and the values of the chosen rows are put together from their
//! byte streams into another, both kept for the whole read.
//!
//! Only what a metrics file holds is read this way (see `writer::metric_columns`): a flat column of
//! doubles split into byte streams, in data pages of version 1, uncompressed or in zstd, with no row left without a
//! value, as the page index must tell. Anything else is left to the Arrow reader.

mod header;
#[cfg(test)]
mod tests;

use std::{ops::Range, sync::Arc};

use bytes::Bytes;
use kernel::{Error, Result};
use object_store::{ObjectStore, path::Path};
use parquet::{
    basic::{Compression, Type as PhysicalType},
    file::metadata::ParquetMetaData,
};

use super::ParquetReader;

/// `Encoding::BYTE_STREAM_SPLIT`, as a page header numbers it.
const BYTE_STREAM_SPLIT: i32 = 9;

/// `Encoding::RLE`, as a page header numbers it.
const RLE: i32 = 3;

/// A page to read, and which of its rows.
struct Wanted {
    /// The page, its header included, in the file.
    bytes: Range<u64>,
    /// Rows the page holds.
    rows: usize,
    zstd: bool,
    /// The chosen rows, counted in the page, in order.
    chosen: Vec<Range<usize>>,
}

/// A page read from the store, with its header.
struct Page {
    bytes: Bytes,
    header: header::DataPage,
    zstd: bool,
    chosen: Vec<Range<usize>>,
}

/// The values of the chosen rows of a float column, page by page.
pub struct FloatRows {
    pages: std::vec::IntoIter<Page>,
    /// Values carry levels before them.
    nullable: bool,
    decompressor: Option<zstd::bulk::Decompressor<'static>>,
    decompressed: Vec<u8>,
    values: Vec<f64>,
}

impl ParquetReader {
    /// The values of `column` at `rows` of one file, ascending and apart, or `None` when the
    /// column's pages cannot be read here (see the module documentation). `size_bytes` is the
    /// object's size, as the catalog records it.
    pub async fn float_rows_from_store(
        &self,
        store: &Arc<dyn ObjectStore>,
        object_key: &str,
        size_bytes: u64,
        column: &str,
        rows: &[Range<u64>],
    ) -> Result<Option<FloatRows>> {
        let location = Path::from(object_key);

        let metadata = self.indexed_metadata(store, &location, size_bytes).await?;

        let Some((nullable, wanted)) = wanted(metadata.metadata(), column, rows) else {
            return Ok(None);
        };

        let mut ranges: Vec<Range<u64>> = Vec::new();

        for page in &wanted {
            match ranges.last_mut() {
                Some(last) if last.end == page.bytes.start => last.end = page.bytes.end,
                _ => ranges.push(page.bytes.clone()),
            }
        }

        let fetched = store
            .get_ranges(&location, &ranges)
            .await
            .map_err(|error| Error::internal(format!("parquet float pages: {error}")))?;

        let mut pages = Vec::with_capacity(wanted.len());
        let mut range = 0;

        for page in wanted {
            while ranges[range].end < page.bytes.end {
                range += 1;
            }

            let start = (page.bytes.start - ranges[range].start) as usize;
            let bytes =
                fetched[range].slice(start..start + (page.bytes.end - page.bytes.start) as usize);

            let Some(header) = header::data_page(&bytes)? else {
                return Ok(None);
            };

            let readable = header.encoding == BYTE_STREAM_SPLIT
                && (!nullable || header.level_encoding == RLE)
                && header.values == page.rows
                && header.header_bytes + header.compressed_bytes <= bytes.len();

            if !readable {
                return Ok(None);
            }

            pages.push(Page {
                bytes,
                header,
                zstd: page.zstd,
                chosen: page.chosen,
            });
        }

        Ok(Some(FloatRows {
            pages: pages.into_iter(),
            nullable,
            decompressor: None,
            decompressed: Vec::new(),
            values: Vec::new(),
        }))
    }
}

impl FloatRows {
    /// The values of the chosen rows of the next page, `None` after the last.
    pub fn next_rows(&mut self) -> Result<Option<&[f64]>> {
        let Some(page) = self.pages.next() else {
            return Ok(None);
        };

        let header = &page.header;
        let body = &page.bytes[header.header_bytes..header.header_bytes + header.compressed_bytes];

        let data: &[u8] = if page.zstd {
            let decompressor = match &mut self.decompressor {
                Some(decompressor) => decompressor,
                None => self
                    .decompressor
                    .insert(zstd::bulk::Decompressor::new().map_err(|error| decoding(&error))?),
            };

            self.decompressed.clear();
            self.decompressed.reserve(header.uncompressed_bytes);

            let decompressed = decompressor
                .decompress_to_buffer(body, &mut self.decompressed)
                .map_err(|error| decoding(&error))?;

            if decompressed != header.uncompressed_bytes {
                return Err(decoding(&"a page of another size than its header says"));
            }

            &self.decompressed
        } else {
            body
        };

        let streams = if self.nullable {
            let levels = data
                .first_chunk::<4>()
                .map(|length| u32::from_le_bytes(*length) as usize)
                .ok_or_else(|| decoding(&"a page that ends in its levels"))?;

            data.get(4 + levels..)
                .ok_or_else(|| decoding(&"a page that ends in its levels"))?
        } else {
            data
        };

        let count = header.values;

        if streams.len() < count * 8 {
            return Err(decoding(&"a page that ends in its values"));
        }

        self.values.clear();

        for rows in &page.chosen {
            joined(&streams[..count * 8], count, rows.clone(), &mut self.values);
        }

        Ok(Some(&self.values))
    }
}

/// Whether the column carries levels, and the pages holding `rows` with the rows chosen in each,
/// or `None` when they cannot be read here.
fn wanted(
    metadata: &ParquetMetaData,
    column: &str,
    rows: &[Range<u64>],
) -> Option<(bool, Vec<Wanted>)> {
    let schema = metadata.file_metadata().schema_descr();

    let column = (0..schema.num_columns()).find(|place| {
        let path = schema.column(*place);
        path.path().parts().len() == 1 && path.name() == column
    })?;

    let descriptor = schema.column(column);

    if descriptor.physical_type() != PhysicalType::DOUBLE
        || descriptor.max_rep_level() > 0
        || descriptor.max_def_level() > 1
    {
        return None;
    }

    let nullable = descriptor.max_def_level() == 1;
    let offsets = metadata.offset_index()?;
    let mut wanted: Vec<(usize, usize, Wanted)> = Vec::new();
    let mut group_start = 0u64;

    for (group, row_group) in metadata.row_groups().iter().enumerate() {
        let group_end = group_start + u64::try_from(row_group.num_rows()).ok()?;
        let chunk = row_group.column(column);
        let locations = offsets.get(group)?.get(column)?.page_locations();
        let index = metadata
            .column_index()
            .and_then(|index| index.get(group)?.get(column));

        let page_start = |page: usize| {
            locations
                .get(page)
                .map_or(group_end - group_start, |location| {
                    location.first_row_index as u64
                })
        };

        for range in rows {
            let (start, end) = (range.start.max(group_start), range.end.min(group_end));

            if start >= end {
                continue;
            }

            let zstd = match chunk.compression() {
                Compression::UNCOMPRESSED => false,
                Compression::ZSTD(_) => true,
                _ => return None,
            };

            if chunk.dictionary_page_offset().is_some() {
                return None;
            }

            let (start, end) = (start - group_start, end - group_start);

            let first = locations
                .partition_point(|location| location.first_row_index as u64 <= start)
                .checked_sub(1)?;

            for (page, location) in locations.iter().enumerate().skip(first) {
                let held = page_start(page)..page_start(page + 1);

                if held.start >= end {
                    break;
                }

                if nullable && index?.null_count(page) != Some(0) {
                    return None;
                }

                let chosen = (start.max(held.start) - held.start) as usize
                    ..(end.min(held.end) - held.start) as usize;

                match wanted.last_mut() {
                    Some((last_group, last_page, last))
                        if (*last_group, *last_page) == (group, page) =>
                    {
                        last.chosen.push(chosen);
                    }
                    _ => {
                        let offset = u64::try_from(location.offset).ok()?;
                        let size = u64::try_from(location.compressed_page_size).ok()?;

                        wanted.push((
                            group,
                            page,
                            Wanted {
                                bytes: offset..offset + size,
                                rows: (held.end - held.start) as usize,
                                zstd,
                                chosen: vec![chosen],
                            },
                        ));
                    }
                }
            }
        }

        group_start = group_end;
    }

    Some((
        nullable,
        wanted.into_iter().map(|(_, _, page)| page).collect(),
    ))
}

/// Puts together the doubles of `rows` from the eight byte streams of `count` values each in
/// `streams`, the least significant first.
fn joined(streams: &[u8], count: usize, rows: Range<usize>, into: &mut Vec<f64>) {
    let stream = |byte: usize| &streams[byte * count..(byte + 1) * count][rows.clone()];
    let bytes: [&[u8]; 8] = std::array::from_fn(stream);

    into.extend((0..rows.len()).map(|row| f64::from_le_bytes(bytes.map(|stream| stream[row]))));
}

fn decoding(error: &dyn std::fmt::Display) -> Error {
    Error::internal(format!("parquet float pages: {error}"))
}
