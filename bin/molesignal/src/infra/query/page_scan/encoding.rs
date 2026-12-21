// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! The values of a data page as they are encoded: codes into the column's dictionary, or the
//! plain values back to back. Nothing is copied out of the page, and which rows hold a value is
//! told from its definition levels.

use parquet::{
    basic::Encoding,
    column::page::Page,
    errors::{ParquetError, Result},
};

/// The most bits a dictionary code takes.
const MAX_CODE_BITS: usize = 32;

/// A data page's values, and the rows of the page that hold them.
pub(super) struct Values<'a> {
    pub(super) encoded: Encoded<'a>,
    /// The row of each value, counted from the page's first; `None` when every row holds one.
    pub(super) rows: Option<Vec<u32>>,
}

pub(super) enum Encoded<'a> {
    /// A code into the dictionary for each value.
    Codes(Vec<u32>),
    /// Plain values: 8 bytes each, or a 4-byte length before the bytes of each.
    Plain(&'a [u8]),
}

/// The values of `page`, a data page of a flat column of `rows` rows that is nullable when
/// `nullable`.
pub(super) fn values(page: &Page, rows: usize, nullable: bool) -> Result<Values<'_>> {
    let (levels, body, encoding) = match page {
        Page::DataPage { buf, encoding, .. } if nullable => {
            let (length, rest) = buf
                .split_first_chunk::<4>()
                .ok_or_else(|| corrupt("a page ends before its levels"))?;
            let length = u32::from_le_bytes(*length) as usize;

            let (levels, body) = rest
                .split_at_checked(length)
                .ok_or_else(|| corrupt("levels run past their page"))?;

            (Some(levels), body, *encoding)
        }
        Page::DataPage { buf, encoding, .. } => (None, buf.as_ref(), *encoding),
        Page::DataPageV2 {
            buf,
            encoding,
            def_levels_byte_len,
            rep_levels_byte_len,
            ..
        } => {
            let start = *rep_levels_byte_len as usize;
            let end = start + *def_levels_byte_len as usize;
            let levels = buf
                .get(start..end)
                .ok_or_else(|| corrupt("levels run past their page"))?;

            (nullable.then_some(levels), &buf[end..], *encoding)
        }
        Page::DictionaryPage { .. } => return Err(corrupt("a dictionary among the data pages")),
    };

    let rows = match levels {
        Some(levels) => present(levels, rows)?,
        None => None,
    };

    Ok(match encoding {
        Encoding::PLAIN => Values {
            encoded: Encoded::Plain(body),
            rows,
        },
        Encoding::RLE_DICTIONARY | Encoding::PLAIN_DICTIONARY => {
            let count = rows.as_ref().map(Vec::len);
            let count = count.unwrap_or(page.num_values() as usize);

            Values {
                encoded: Encoded::Codes(codes(body, count)?),
                rows,
            }
        }
        other => return Err(corrupt(&format!("a page encoded as {other}"))),
    })
}

/// The rows whose definition level says they hold a value; `None` when all `rows` do.
fn present(levels: &[u8], rows: usize) -> Result<Option<Vec<u32>>> {
    // One run of ones over the whole page: what the writer makes of a page without nulls.
    let mut runs = Runs::new(levels, 1);

    if let Some(Run::Repeated { value: 1, count }) = runs.following()?
        && count >= rows
    {
        return Ok(None);
    }

    let mut decoded = Vec::with_capacity(rows);
    decode(levels, 1, rows, &mut decoded)?;

    let held: Vec<u32> = (0_u32..)
        .zip(&decoded)
        .filter(|(_, level)| **level == 1)
        .map(|(row, _)| row)
        .collect();

    Ok((held.len() < rows).then_some(held))
}

/// The dictionary codes of a page's `count` values: a byte with their width in bits, then runs.
fn codes(body: &[u8], count: usize) -> Result<Vec<u32>> {
    if count == 0 {
        return Ok(Vec::new());
    }

    let (&bits, runs) = body
        .split_first()
        .ok_or_else(|| corrupt("a page ends before its codes"))?;

    if usize::from(bits) > MAX_CODE_BITS {
        return Err(corrupt("dictionary codes wider than 32 bits"));
    }

    let mut decoded = Vec::with_capacity(count);
    decode(runs, usize::from(bits), count, &mut decoded)?;

    Ok(decoded)
}

/// A run of the RLE and bit-packing hybrid.
enum Run<'a> {
    Repeated {
        value: u32,
        count: usize,
    },
    /// Eight values for every `bits` bytes.
    Packed(&'a [u8]),
}

struct Runs<'a> {
    bytes: &'a [u8],
    bits: usize,
}

impl<'a> Runs<'a> {
    fn new(bytes: &'a [u8], bits: usize) -> Self {
        Self { bytes, bits }
    }

    fn following(&mut self) -> Result<Option<Run<'a>>> {
        if self.bytes.is_empty() {
            return Ok(None);
        }

        let header = self.varint()?;

        if header & 1 == 1 {
            // The last run may be cut short of its padding.
            let length = ((header >> 1) as usize).saturating_mul(self.bits);
            let (packed, rest) = self.bytes.split_at(length.min(self.bytes.len()));
            self.bytes = rest;

            return Ok(Some(Run::Packed(packed)));
        }

        let (value, rest) = self
            .bytes
            .split_at_checked(self.bits.div_ceil(8))
            .ok_or_else(|| corrupt("a run ends before its value"))?;
        self.bytes = rest;

        let mut word = [0; 4];
        word[..value.len()].copy_from_slice(value);

        Ok(Some(Run::Repeated {
            value: u32::from_le_bytes(word),
            count: (header >> 1) as usize,
        }))
    }

    fn varint(&mut self) -> Result<u64> {
        let mut value = 0_u64;

        for shift in (0..64).step_by(7) {
            let (&byte, rest) = self
                .bytes
                .split_first()
                .ok_or_else(|| corrupt("a run ends in its header"))?;
            self.bytes = rest;
            value |= u64::from(byte & 0x7f) << shift;

            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }

        Err(corrupt("a run header longer than 64 bits"))
    }
}

/// Appends the first `count` values of `bits` bits each that `bytes` holds in runs to `into`.
fn decode(bytes: &[u8], bits: usize, count: usize, into: &mut Vec<u32>) -> Result<()> {
    let end = into.len() + count;
    let mut runs = Runs::new(bytes, bits);

    while into.len() < end {
        let left = end - into.len();

        match runs.following()? {
            Some(Run::Repeated { value, count }) => {
                into.resize(into.len() + count.min(left), value);
            }
            Some(Run::Packed(packed)) => unpack(packed, bits, left, into),
            None => return Err(corrupt("a page holds fewer values than it says")),
        }
    }

    Ok(())
}

/// Appends up to `count` values of `bits` bits each, packed from the lowest bit up.
fn unpack(packed: &[u8], bits: usize, count: usize, into: &mut Vec<u32>) {
    let count = match bits {
        0 => count,
        bits => count.min(packed.len() * 8 / bits),
    };
    let mask = (1_u64 << bits) - 1;

    // Whole words while eight bytes follow the value's first; the few after them byte by byte.
    let whole = match bits {
        0 => count,
        bits => (packed.len().saturating_sub(7) * 8 / bits).min(count),
    };

    into.extend((0..whole).map(|index| {
        let bit = index * bits;
        let word = packed
            .get(bit / 8..)
            .and_then(|bytes| bytes.first_chunk::<8>())
            .map_or(0, |bytes| u64::from_le_bytes(*bytes));

        ((word >> (bit % 8)) & mask) as u32
    }));

    into.extend((whole..count).map(|index| {
        let bit = index * bits;
        let mut word = [0; 8];

        for (into, byte) in word.iter_mut().zip(&packed[bit / 8..]) {
            *into = *byte;
        }

        ((u64::from_le_bytes(word) >> (bit % 8)) & mask) as u32
    }));
}

pub(super) fn corrupt(reason: &str) -> ParquetError {
    ParquetError::General(format!("page scan: {reason}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decoded(bytes: &[u8], bits: usize, count: usize) -> Vec<u32> {
        let mut into = Vec::new();
        decode(bytes, bits, count, &mut into).unwrap();
        into
    }

    #[test]
    fn repeated_and_packed_runs_follow_each_other() {
        // Five times 3, then eight values of 3 bits, 0 to 7, packed in 3 bytes.
        let bytes = [
            5 << 1,
            3,
            (1 << 1) | 1,
            0b1000_1000,
            0b1100_0110,
            0b1111_1010,
        ];

        assert_eq!(
            decoded(&bytes, 3, 13),
            [3, 3, 3, 3, 3, 0, 1, 2, 3, 4, 5, 6, 7]
        );
        assert_eq!(decoded(&bytes, 3, 7), [3, 3, 3, 3, 3, 0, 1]);
    }

    #[test]
    fn every_width_unpacks_what_was_packed() {
        for bits in 1..=32_usize {
            let values: Vec<u32> = (0..40_u32)
                .map(|index| {
                    let mixed = u64::from(index).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 20;
                    (mixed & ((1_u64 << bits) - 1)) as u32
                })
                .collect();

            let mut packed = vec![0_u8; values.len() * bits / 8];

            for (index, value) in values.iter().enumerate() {
                for bit in 0..bits {
                    let at = index * bits + bit;
                    packed[at / 8] |= (((value >> bit) & 1) as u8) << (at % 8);
                }
            }

            let mut bytes = vec![((values.len() / 8) << 1) as u8 | 1];
            bytes.extend(&packed);

            assert_eq!(decoded(&bytes, bits, values.len()), values, "{bits} bits");
        }
    }

    #[test]
    fn a_page_that_ends_early_is_an_error() {
        assert!(decode(&[2 << 1, 1], 1, 3, &mut Vec::new()).is_err());
        assert!(decode(&[0x80], 1, 1, &mut Vec::new()).is_err());
    }

    #[test]
    fn rows_without_a_value_are_found_from_the_levels() {
        // Three present, two missing, one present.
        let levels = [3 << 1, 1, 2 << 1, 0, 1 << 1, 1];

        assert_eq!(present(&levels, 6).unwrap(), Some(vec![0, 1, 2, 5]));
        assert_eq!(present(&[6 << 1, 1], 6).unwrap(), None);
    }
}
