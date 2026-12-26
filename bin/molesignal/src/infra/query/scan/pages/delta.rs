// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Integers stored as the differences between one and the next (`DELTA_BINARY_PACKED`): blocks of
//! differences, each with the least of them, in miniblocks that pack what is left of a difference
//! in as few bits as the largest one of the miniblock takes.

use parquet::errors::Result;

use super::encoding::corrupt;

/// Most values taken from a page's header before any is read: a page holds far fewer.
const RESERVED: usize = 1 << 20;

/// The first `count` integers of a page.
pub(super) fn integers(bytes: &[u8], count: usize) -> Result<Vec<i64>> {
    let mut bytes = bytes;

    let block = length(varint(&mut bytes)?)?;
    let miniblocks = length(varint(&mut bytes)?)?;
    let held = length(varint(&mut bytes)?)?;
    let first = signed(varint(&mut bytes)?);

    if held < count {
        return Err(corrupt("fewer integers than values"));
    }

    let mut values = Vec::with_capacity(count.min(RESERVED));

    if count == 0 {
        return Ok(values);
    }

    let miniblock = block
        .checked_div(miniblocks)
        .filter(|size| *size > 0 && size % 32 == 0)
        .ok_or_else(|| corrupt("miniblocks that do not make a block"))?;

    let mut value = first;
    values.push(value);

    while values.len() < count {
        let least = signed(varint(&mut bytes)?);
        let widths = take(&mut bytes, miniblocks)?;

        for bits in widths.iter().map(|bits| usize::from(*bits)) {
            let left = count - values.len();

            if left == 0 {
                break;
            }

            if bits > 64 {
                return Err(corrupt("differences wider than 64 bits"));
            }

            let packed = take(&mut bytes, miniblock / 8 * bits)?;
            unpack(packed, bits, left.min(miniblock), |difference| {
                value = value.wrapping_add(least).wrapping_add(difference as i64);
                values.push(value);
            });
        }
    }

    Ok(values)
}

/// Gives the first `count` values of `bits` bits each, packed from the lowest bit up.
fn unpack(packed: &[u8], bits: usize, count: usize, mut each: impl FnMut(u64)) {
    if bits == 0 {
        (0..count).for_each(|_| each(0));
        return;
    }

    let mask = u64::MAX >> (64 - bits);

    for index in 0..count {
        let bit = index * bits;
        let rest = packed.get(bit / 8..).unwrap_or_default();

        // A value and the bits before it take nine bytes at most.
        let word = match rest.first_chunk::<8>() {
            Some(bytes) if bit % 8 + bits <= 64 => u64::from_le_bytes(*bytes) >> (bit % 8),
            _ => {
                let mut wide = [0; 16];
                let length = rest.len().min(wide.len());
                wide[..length].copy_from_slice(&rest[..length]);

                (u128::from_le_bytes(wide) >> (bit % 8)) as u64
            }
        };

        each(word & mask);
    }
}

fn take<'a>(bytes: &mut &'a [u8], length: usize) -> Result<&'a [u8]> {
    let (taken, rest) = bytes
        .split_at_checked(length)
        .ok_or_else(|| corrupt("differences run past their page"))?;
    *bytes = rest;

    Ok(taken)
}

fn length(value: u64) -> Result<usize> {
    usize::try_from(value).map_err(|_| corrupt("a length past what memory holds"))
}

/// The sign is the lowest bit.
fn signed(value: u64) -> i64 {
    (value >> 1) as i64 ^ -((value & 1) as i64)
}

/// A number in groups of seven bits, the lowest first.
pub(super) fn varint(bytes: &mut &[u8]) -> Result<u64> {
    let mut value = 0_u64;

    for shift in (0..64).step_by(7) {
        let (&byte, rest) = bytes
            .split_first()
            .ok_or_else(|| corrupt("a page ends in a number"))?;
        *bytes = rest;
        value |= u64::from(byte & 0x7f) << shift;

        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }

    Err(corrupt("a number longer than 64 bits"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn differences_add_up_to_the_values() {
        // The first value 7, then the differences -2, -2, -2, 1, 1, 1, 1: an example of the
        // format's specification, in a block of 128 with 4 miniblocks.
        let mut bytes = vec![0x80, 0x01, 4, 8, 14, 3, 2, 0, 0, 0];
        bytes.extend([0b1100_0000, 0b0011_1111]);
        bytes.extend([0; 6]);

        assert_eq!(integers(&bytes, 8).unwrap(), [7, 5, 3, 1, 2, 3, 4, 5]);
        assert_eq!(integers(&bytes, 3).unwrap(), [7, 5, 3]);
    }

    #[test]
    fn every_width_unpacks_what_was_packed() {
        for bits in 1..=64_usize {
            let mask = u64::MAX >> (64 - bits);
            let expected: Vec<u64> = (0..32_u64)
                .map(|index| index.wrapping_mul(0x9e37_79b9_7f4a_7c15) & mask)
                .collect();

            let mut packed = vec![0_u8; expected.len() * bits / 8];

            for (index, value) in expected.iter().enumerate() {
                for bit in 0..bits {
                    let at = index * bits + bit;
                    packed[at / 8] |= (((value >> bit) & 1) as u8) << (at % 8);
                }
            }

            let mut unpacked = Vec::new();
            unpack(&packed, bits, 32, |value| unpacked.push(value));

            assert_eq!(unpacked, expected, "{bits} bits");
        }
    }

    #[test]
    fn a_page_that_ends_early_or_holds_too_few_is_an_error() {
        assert!(integers(&[0x80, 0x01, 4, 8, 14, 3, 2, 0], 8).is_err());
        assert!(integers(&[0x80, 0x01, 4, 8, 14, 3, 2, 0, 0, 0, 0xc0], 8).is_err());
        assert!(integers(&[0x80, 0x01, 4, 1, 14], 2).is_err());
        assert_eq!(integers(&[0x80, 0x01, 4, 1, 14], 1).unwrap(), [7]);
    }
}
