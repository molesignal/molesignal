// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! The header before each page of a column chunk, in Thrift's compact protocol. The parquet crate
//! keeps its own reader of it to itself, and only what a data page of version 1 needs is read
//! here; every other field is stepped over.

use kernel::{Error, Result};

/// `PageType::DATA_PAGE`.
const DATA_PAGE: i32 = 0;

/// What the header of a data page of version 1 says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DataPage {
    /// Bytes of the header itself, before the page's body.
    pub(super) header_bytes: usize,
    pub(super) uncompressed_bytes: usize,
    pub(super) compressed_bytes: usize,
    /// Values with their levels: rows, as the column is flat.
    pub(super) values: usize,
    pub(super) encoding: i32,
    pub(super) level_encoding: i32,
}

/// The header at the start of `bytes`: `None` when it is not a data page of version 1.
pub(super) fn data_page(bytes: &[u8]) -> Result<Option<DataPage>> {
    let mut input = Input { bytes, at: 0 };
    let mut page_type = None;
    let mut sizes = (None, None);
    let mut data = None;
    let mut last = 0;

    while let Some((id, kind)) = input.field(&mut last)? {
        match (id, kind) {
            (1, I32) => page_type = Some(input.int()? as i32),
            (2, I32) => sizes.0 = Some(input.size()?),
            (3, I32) => sizes.1 = Some(input.size()?),
            (5, STRUCT) => data = Some(data_page_header(&mut input)?),
            _ => input.skip(kind, Within::Field, 0)?,
        }
    }

    let (Some(DATA_PAGE), (Some(uncompressed_bytes), Some(compressed_bytes)), Some(data)) =
        (page_type, sizes, data)
    else {
        return Ok(None);
    };

    Ok(Some(DataPage {
        header_bytes: input.at,
        uncompressed_bytes,
        compressed_bytes,
        values: data.0,
        encoding: data.1,
        level_encoding: data.2,
    }))
}

/// `(num_values, encoding, definition_level_encoding)` of a `DataPageHeader`.
fn data_page_header(input: &mut Input<'_>) -> Result<(usize, i32, i32)> {
    let (mut values, mut encoding, mut levels) = (None, None, None);
    let mut last = 0;

    while let Some((id, kind)) = input.field(&mut last)? {
        match (id, kind) {
            (1, I32) => values = Some(input.size()?),
            (2, I32) => encoding = Some(input.int()? as i32),
            (3, I32) => levels = Some(input.int()? as i32),
            _ => input.skip(kind, Within::Field, 0)?,
        }
    }

    match (values, encoding, levels) {
        (Some(values), Some(encoding), Some(levels)) => Ok((values, encoding, levels)),
        _ => Err(corrupt("a data page header without its sizes")),
    }
}

// Compact-protocol types.
const TRUE: u8 = 1;
const FALSE: u8 = 2;
const BYTE: u8 = 3;
const I16: u8 = 4;
const I32: u8 = 5;
const I64: u8 = 6;
const DOUBLE: u8 = 7;
const BINARY: u8 = 8;
const LIST: u8 = 9;
const SET: u8 = 10;
const MAP: u8 = 11;
const STRUCT: u8 = 12;

/// Structs nested deeper than this are taken for a corrupt header.
const DEEPEST: usize = 16;

/// Where a value lies, which decides how a boolean is stored.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Within {
    Field,
    Collection,
}

struct Input<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Input<'_> {
    fn byte(&mut self) -> Result<u8> {
        let byte = *self
            .bytes
            .get(self.at)
            .ok_or_else(|| corrupt("a page header that ends early"))?;

        self.at += 1;
        Ok(byte)
    }

    fn varint(&mut self) -> Result<u64> {
        let mut value = 0u64;

        for shift in (0..64).step_by(7) {
            let byte = self.byte()?;
            value |= u64::from(byte & 0x7f) << shift;

            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }

        Err(corrupt("a page header with an overlong number"))
    }

    /// A zigzag integer, of any width.
    fn int(&mut self) -> Result<i64> {
        let value = self.varint()?;
        Ok((value >> 1) as i64 ^ -((value & 1) as i64))
    }

    fn size(&mut self) -> Result<usize> {
        usize::try_from(self.int()?).map_err(|_| corrupt("a negative size in a page header"))
    }

    fn advance(&mut self, bytes: usize) -> Result<()> {
        match self.at.checked_add(bytes) {
            Some(end) if end <= self.bytes.len() => {
                self.at = end;
                Ok(())
            }
            _ => Err(corrupt("a page header that ends early")),
        }
    }

    /// The next field of a struct as `(id, type)`, `None` at its end. `last` is the id before.
    fn field(&mut self, last: &mut i16) -> Result<Option<(i16, u8)>> {
        let byte = self.byte()?;

        if byte == 0 {
            return Ok(None);
        }

        let delta = (byte >> 4) as i16;

        *last = match delta {
            0 => i16::try_from(self.int()?).map_err(|_| corrupt("a field id out of range"))?,
            _ => last.wrapping_add(delta),
        };

        Ok(Some((*last, byte & 0x0f)))
    }

    /// Steps over a value of `kind`, a field of a struct or an element of a collection.
    fn skip(&mut self, kind: u8, within: Within, depth: usize) -> Result<()> {
        if depth > DEEPEST {
            return Err(corrupt("a page header nested too deep"));
        }

        match kind {
            // A field's boolean is in its type; an element's takes a byte.
            TRUE | FALSE if within == Within::Collection => self.advance(1),
            TRUE | FALSE => Ok(()),
            BYTE => self.advance(1),
            I16 | I32 | I64 => self.varint().map(drop),
            DOUBLE => self.advance(8),
            BINARY => {
                let length = self.varint()?;
                self.advance(usize::try_from(length).unwrap_or(usize::MAX))
            }
            LIST | SET => {
                let header = self.byte()?;

                let count = match header >> 4 {
                    15 => usize::try_from(self.varint()?).unwrap_or(usize::MAX),
                    count => count as usize,
                };

                (0..count).try_for_each(|_| self.skip(header & 0x0f, Within::Collection, depth + 1))
            }
            MAP => {
                let count = usize::try_from(self.varint()?).unwrap_or(usize::MAX);

                if count == 0 {
                    return Ok(());
                }

                let kinds = self.byte()?;

                (0..count).try_for_each(|_| {
                    self.skip(kinds >> 4, Within::Collection, depth + 1)?;
                    self.skip(kinds & 0x0f, Within::Collection, depth + 1)
                })
            }
            STRUCT => {
                let mut last = 0;

                while let Some((_, kind)) = self.field(&mut last)? {
                    self.skip(kind, Within::Field, depth + 1)?;
                }

                Ok(())
            }
            _ => Err(corrupt("a page header field of no known type")),
        }
    }
}

fn corrupt(reason: &str) -> Error {
    Error::internal(format!("parquet page header: {reason}"))
}

#[cfg(test)]
mod tests;
