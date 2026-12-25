// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! The bytes of one WAL object: the WAL records of one group commit.
//!
//! ```text
//! magic | flags u8 | body | crc32c(everything before) u32 LE
//! flags = 0: body as it is; flags = 1: nonce(12) | AES-GCM(body), sealed with the KEK
//!
//! "MSW1" body = records                                    a log of one kind (trace candidates)
//! "MSW2" body = count u32 LE | section*                    the datasets of one node
//!      section = id_len u16 LE | dataset id | records      one dataset's records, in order
//!      records = count u32 LE | (len u32 LE | record)*
//! ```
//!
//! Each record is one [`super::super::wal_record`] payload (an Arrow IPC batch). The checksum
//! tells a damaged object from a valid one even when it is not sealed.

use anyhow::{Result, anyhow, bail};
use domain::storage::PhysicalDatasetId;
use postgres::cipher::CipherRootKey;

const RECORDS: &[u8; 4] = b"MSW1";
const SECTIONS: &[u8; 4] = b"MSW2";
const SEALED: u8 = 1;
const NONCE_LEN: usize = 12;

/// The records of one dataset in a WAL object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub dataset_id: PhysicalDatasetId,
    pub records: Vec<Vec<u8>>,
}

/// Encodes `records` as one WAL object, sealed when `cipher` is given.
pub fn encode<'a>(
    records: impl IntoIterator<Item = &'a [u8]>,
    cipher: Option<&CipherRootKey>,
) -> Result<Vec<u8>> {
    let records: Vec<&[u8]> = records.into_iter().collect();
    let mut body = Vec::with_capacity(records_size(&records));
    write_records(&mut body, &records)?;
    envelope(RECORDS, &body, cipher)
}

/// The records of a WAL object made by [`encode`]. A damaged object, or a sealed one without the
/// key, is an error.
pub fn decode(bytes: &[u8], cipher: Option<&CipherRootKey>) -> Result<Vec<Vec<u8>>> {
    let body = open(RECORDS, bytes, cipher)?;
    let mut rest = body.as_slice();
    let records = read_records(&mut rest)?;
    finished(rest)?;
    Ok(records)
}

/// Encodes the records of several datasets as one WAL object, sealed when `cipher` is given.
pub fn encode_sections<'a>(
    sections: &[(&'a PhysicalDatasetId, Vec<&'a [u8]>)],
    cipher: Option<&CipherRootKey>,
) -> Result<Vec<u8>> {
    let size = 4 + sections
        .iter()
        .map(|(id, records)| 2 + id.as_str().len() + records_size(records))
        .sum::<usize>();

    let mut body = Vec::with_capacity(size);
    body.extend_from_slice(&u32::try_from(sections.len())?.to_le_bytes());

    for (dataset_id, records) in sections {
        let id = dataset_id.as_str().as_bytes();
        body.extend_from_slice(&u16::try_from(id.len())?.to_le_bytes());
        body.extend_from_slice(id);
        write_records(&mut body, records)?;
    }

    envelope(SECTIONS, &body, cipher)
}

/// The sections of a WAL object made by [`encode_sections`]. A damaged object, or a sealed one
/// without the key, is an error.
pub fn decode_sections(bytes: &[u8], cipher: Option<&CipherRootKey>) -> Result<Vec<Section>> {
    let body = open(SECTIONS, bytes, cipher)?;
    let mut rest = body.as_slice();
    let count = take_u32(&mut rest)? as usize;
    let mut sections = Vec::with_capacity(count.min(4096));

    for _ in 0..count {
        let id_len = take_u16(&mut rest)? as usize;
        let id = take(&mut rest, id_len)?;
        let id = std::str::from_utf8(id).map_err(|_| anyhow!("WAL section id is not UTF-8"))?;

        sections.push(Section {
            dataset_id: PhysicalDatasetId::from_string(id),
            records: read_records(&mut rest)?,
        });
    }

    finished(rest)?;
    Ok(sections)
}

fn records_size(records: &[&[u8]]) -> usize {
    4 + records.iter().map(|record| 4 + record.len()).sum::<usize>()
}

fn write_records(body: &mut Vec<u8>, records: &[&[u8]]) -> Result<()> {
    body.extend_from_slice(&u32::try_from(records.len())?.to_le_bytes());

    for record in records {
        body.extend_from_slice(&u32::try_from(record.len())?.to_le_bytes());
        body.extend_from_slice(record);
    }

    Ok(())
}

fn envelope(magic: &[u8; 4], body: &[u8], cipher: Option<&CipherRootKey>) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(body.len() + NONCE_LEN + 32);
    out.extend_from_slice(magic);

    match cipher {
        Some(key) => {
            let (nonce, sealed) = key
                .seal(body)
                .map_err(|error| anyhow!("wal seal: {error}"))?;

            if nonce.len() != NONCE_LEN {
                bail!("wal seal produced a {}-byte nonce", nonce.len());
            }

            out.push(SEALED);
            out.extend_from_slice(&nonce);
            out.extend_from_slice(&sealed);
        }
        None => {
            out.push(0);
            out.extend_from_slice(body);
        }
    }

    let checksum = crc32c::crc32c(&out);
    out.extend_from_slice(&checksum.to_le_bytes());
    Ok(out)
}

/// The body of an object of the kind `magic` names, checked and opened.
fn open(magic: &[u8; 4], bytes: &[u8], cipher: Option<&CipherRootKey>) -> Result<Vec<u8>> {
    if bytes.len() < magic.len() + 1 + 4 || &bytes[..magic.len()] != magic {
        bail!("not a WAL object of this kind");
    }

    let (framed, checksum) = bytes.split_at(bytes.len() - 4);
    let expected = u32::from_le_bytes(checksum.try_into()?);

    if crc32c::crc32c(framed) != expected {
        bail!("WAL object checksum mismatch");
    }

    let flags = framed[magic.len()];
    let payload = &framed[magic.len() + 1..];

    match flags {
        0 => Ok(payload.to_vec()),
        SEALED => {
            let key = cipher.ok_or_else(|| anyhow!("WAL object is sealed but no key is set"))?;

            if payload.len() < NONCE_LEN {
                bail!("sealed WAL object too short");
            }

            let (nonce, sealed) = payload.split_at(NONCE_LEN);

            key.open(nonce, sealed)
                .map_err(|error| anyhow!("wal open: {error}"))
        }
        other => bail!("unknown WAL object flags {other}"),
    }
}

fn read_records(rest: &mut &[u8]) -> Result<Vec<Vec<u8>>> {
    let count = take_u32(rest)? as usize;
    let mut records = Vec::with_capacity(count.min(4096));

    for _ in 0..count {
        let len = take_u32(rest)? as usize;
        records.push(take(rest, len)?.to_vec());
    }

    Ok(records)
}

fn finished(rest: &[u8]) -> Result<()> {
    if !rest.is_empty() {
        bail!("WAL object has {} trailing bytes", rest.len());
    }

    Ok(())
}

fn take<'a>(rest: &mut &'a [u8], len: usize) -> Result<&'a [u8]> {
    if rest.len() < len {
        bail!("WAL object runs past its end");
    }

    let (head, tail) = rest.split_at(len);
    *rest = tail;
    Ok(head)
}

fn take_u32(rest: &mut &[u8]) -> Result<u32> {
    Ok(u32::from_le_bytes(take(rest, 4)?.try_into()?))
}

fn take_u16(rest: &mut &[u8]) -> Result<u16> {
    Ok(u16::from_le_bytes(take(rest, 2)?.try_into()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> CipherRootKey {
        CipherRootKey::from_base64("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap()
    }

    #[test]
    fn records_round_trip_plain_and_sealed() {
        let records: [&[u8]; 3] = [b"first", b"", b"third record"];

        let plain = encode(records, None).unwrap();
        assert_eq!(decode(&plain, None).unwrap(), records.map(<[u8]>::to_vec));

        let sealed = encode(records, Some(&key())).unwrap();
        assert!(!sealed.windows(5).any(|window| window == b"first"));
        assert_eq!(
            decode(&sealed, Some(&key())).unwrap(),
            records.map(<[u8]>::to_vec)
        );
        assert!(
            decode(&sealed, None).is_err(),
            "a sealed object needs the key"
        );
    }

    #[test]
    fn sections_round_trip_plain_and_sealed_and_stay_apart_from_flat_objects() {
        let a = PhysicalDatasetId::from_string("dataset-a");
        let b = PhysicalDatasetId::from_string("dataset-b");
        let sections = [
            (&a, vec![b"a1".as_slice(), b"a2".as_slice()]),
            (&b, vec![b"".as_slice()]),
        ];

        let expected = vec![
            Section {
                dataset_id: a.clone(),
                records: vec![b"a1".to_vec(), b"a2".to_vec()],
            },
            Section {
                dataset_id: b.clone(),
                records: vec![Vec::new()],
            },
        ];

        let plain = encode_sections(&sections, None).unwrap();
        assert_eq!(decode_sections(&plain, None).unwrap(), expected);

        let sealed = encode_sections(&sections, Some(&key())).unwrap();
        assert!(!sealed.windows(9).any(|window| window == b"dataset-a"));
        assert_eq!(decode_sections(&sealed, Some(&key())).unwrap(), expected);

        assert!(
            decode(&plain, None).is_err(),
            "a sectioned object is no flat one"
        );
        let flat = encode([b"x".as_slice()], None).unwrap();
        assert!(decode_sections(&flat, None).is_err());
    }

    #[test]
    fn a_damaged_or_foreign_object_is_refused() {
        let mut bytes = encode([b"payload".as_slice()], None).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0x40;
        assert!(
            decode(&bytes, None)
                .unwrap_err()
                .to_string()
                .contains("checksum")
        );

        assert!(decode(b"PAR1....", None).is_err());
        let whole = encode([b"payload".as_slice()], None).unwrap();
        assert!(decode(&whole[..whole.len() - 1], None).is_err());
    }
}
