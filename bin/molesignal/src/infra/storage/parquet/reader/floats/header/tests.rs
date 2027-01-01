// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

use super::*;

/// A page header of `page_type`, with fields a reader must step over: a CRC, statistics holding
/// a text, a boolean and a list, and a field of an id too far to be told by a difference.
fn header(page_type: u8) -> Vec<u8> {
    let fields: &[&[u8]] = &[
        // 1: type
        &[0x15, page_type << 1],
        // 2: uncompressed_page_size = 100
        &[0x15, 0xC8, 0x01],
        // 3: compressed_page_size = 80
        &[0x15, 0xA0, 0x01],
        // 4: crc
        &[0x15, 0x07],
        // 5: data_page_header, with 1: num_values = 10, 2: encoding = 9
        &[0x1C, 0x15, 0x14, 0x15, 0x12],
        // 3: definition_level_encoding = 3, 4: repetition_level_encoding = 3
        &[0x15, 0x06, 0x15, 0x06],
        // 5: statistics, with 1: a text
        &[0x1C, 0x18, 0x02, b'a', b'b'],
        // 7: true
        &[0x61],
        // 8: a list of two booleans
        &[0x19, 0x21, 0x01, 0x02],
        // The end of the statistics
        &[0x00],
        // The end of data_page_header
        &[0x00],
        // 20: an integer
        &[0x06, 0x28, 0x01],
        // The end of the header
        &[0x00],
        // The page's body
        &[0xFF, 0xFF],
    ];

    fields.concat()
}

#[test]
fn a_data_page_header_is_read() {
    let bytes = header(0);

    assert_eq!(
        data_page(&bytes).unwrap(),
        Some(DataPage {
            header_bytes: bytes.len() - 2,
            uncompressed_bytes: 100,
            compressed_bytes: 80,
            values: 10,
            encoding: 9,
            level_encoding: 3,
        })
    );
}

#[test]
fn other_pages_are_not_data_pages() {
    // A dictionary page and a data page of version 2.
    for page_type in [2, 3] {
        assert_eq!(data_page(&header(page_type)).unwrap(), None);
    }
}

#[test]
fn a_header_that_ends_early_is_an_error() {
    let bytes = header(0);

    for end in [0, 3, 12, 25, bytes.len() - 4] {
        assert!(data_page(&bytes[..end]).is_err(), "cut at {end}");
    }
}
