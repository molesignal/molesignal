// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! What a row's value of one column has to be, tested on whole pages: on what the page index says
//! of a page first, then once for each dictionary value, and only on plain pages value by value.

use std::{ops::RangeInclusive, sync::Arc};

use datafusion::error::Result;
use parquet::{basic::Type as PhysicalType, file::page_index::column_index::ColumnIndexMetaData};

use super::{
    column::Column,
    encoding::{Encoded, Values, corrupt},
};
use crate::infra::query::contains::Search;

/// Fewer than one row in this many still wanted: a text is searched row by row, not page-wide.
const SPARSE: usize = 8;

/// A test of a value. A row without one never passes.
#[derive(Clone)]
pub(super) enum Test {
    /// An integer in the range; the row time is one, in microseconds.
    Within(RangeInclusive<i64>),
    /// The text itself.
    Equal(Arc<str>),
    /// The text itself, ASCII letters in either case.
    Word(&'static str),
    /// A text that holds a needle.
    Contains(Arc<Search>),
}

/// What the page index proves of the rows of a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Proof {
    /// None passes.
    None,
    /// Every one passes.
    All,
    Open,
}

impl Test {
    pub(super) fn physical_type(&self) -> PhysicalType {
        match self {
            Self::Within(_) => PhysicalType::INT64,
            Self::Equal(_) | Self::Word(_) | Self::Contains(_) => PhysicalType::BYTE_ARRAY,
        }
    }

    pub(super) fn searches(&self) -> bool {
        matches!(self, Self::Contains(_))
    }

    /// What the page index proves of `page`. Its bounds may be shorter than the values they stand
    /// for, but a lower and an upper one that are equal are the value itself.
    pub(super) fn proof(&self, column: &Column<'_>, page: usize) -> Proof {
        let Some((index, full)) = column.statistics(page) else {
            return Proof::Open;
        };

        if index.is_null_page(page) {
            return Proof::None;
        }

        let (none, all) = match (self, index) {
            (Self::Within(range), ColumnIndexMetaData::INT64(index)) => {
                let Some((min, max)) = index.min_value(page).zip(index.max_value(page)) else {
                    return Proof::Open;
                };

                (
                    max < range.start() || min > range.end(),
                    range.contains(min) && range.contains(max),
                )
            }
            (Self::Equal(text), ColumnIndexMetaData::BYTE_ARRAY(index)) => {
                let Some((min, max)) = index.min_value(page).zip(index.max_value(page)) else {
                    return Proof::Open;
                };
                let text = text.as_bytes();

                (text < min || text > max, min == text && max == text)
            }
            _ => return Proof::Open,
        };

        match (none, all && full) {
            (true, _) => Proof::None,
            (_, true) => Proof::All,
            _ => Proof::Open,
        }
    }

    /// Clears the flag in `wanted`, one for each value, of every value that fails; `dictionary`
    /// tells which dictionary values pass, by code.
    pub(super) fn retain(
        &self,
        encoded: &Encoded<'_>,
        dictionary: &[u8],
        wanted: &mut [u8],
    ) -> Result<()> {
        match (encoded, self) {
            (Encoded::Codes(codes), _) => {
                if codes.len() < wanted.len() {
                    return Err(corrupt("fewer codes than values").into());
                }

                for (wanted, code) in wanted.iter_mut().zip(codes) {
                    *wanted &= dictionary.get(*code as usize).copied().unwrap_or(0);
                }

                Ok(())
            }
            (Encoded::Plain(bytes), Self::Within(range)) => {
                for (wanted, value) in wanted.iter_mut().zip(integers(bytes)) {
                    *wanted &= u8::from(range.contains(&value));
                }

                Ok(())
            }
            (Encoded::Integers(values), Self::Within(range)) => {
                if values.len() < wanted.len() {
                    return Err(corrupt("fewer integers than values").into());
                }

                for (wanted, value) in wanted.iter_mut().zip(values) {
                    *wanted &= u8::from(range.contains(value));
                }

                Ok(())
            }
            (Encoded::Integers(_), _) => Err(corrupt("integers in a text column").into()),
            (Encoded::Plain(bytes), Self::Equal(text)) => {
                let mut texts = Texts::new(bytes);

                for wanted in wanted {
                    *wanted &= u8::from(texts.advance()? == text.as_bytes());
                }

                Ok(())
            }
            (Encoded::Plain(bytes), Self::Word(word)) => {
                let mut texts = Texts::new(bytes);

                for wanted in wanted {
                    *wanted &= u8::from(texts.advance()?.eq_ignore_ascii_case(word.as_bytes()));
                }

                Ok(())
            }
            (Encoded::Plain(bytes), Self::Contains(search)) => {
                retain_holding(bytes, search, wanted)
            }
        }
    }

    /// Which of a dictionary's plain values pass.
    pub(super) fn passing(&self, dictionary: &[u8]) -> Result<Vec<u8>> {
        match self {
            Self::Within(range) => Ok(integers(dictionary)
                .map(|value| u8::from(range.contains(&value)))
                .collect()),
            Self::Equal(text) => texts(dictionary)?
                .into_iter()
                .map(|value| Ok(u8::from(value == text.as_bytes())))
                .collect(),
            Self::Word(word) => Ok(texts(dictionary)?
                .into_iter()
                .map(|value| u8::from(value.eq_ignore_ascii_case(word.as_bytes())))
                .collect()),
            Self::Contains(search) => {
                let mut scratch = Vec::new();

                Ok(texts(dictionary)?
                    .into_iter()
                    .map(|value| u8::from(search.holds(value, &mut scratch)))
                    .collect())
            }
        }
    }
}

/// Runs `test` with a flag for each value of a page whose rows are flagged in `rows`; a row
/// without a value is no longer wanted.
pub(super) fn by_value(
    values: &Values<'_>,
    rows: &mut [u8],
    test: impl FnOnce(&Encoded<'_>, &mut [u8]) -> Result<()>,
) -> Result<()> {
    let Some(held) = &values.rows else {
        return test(&values.encoded, rows);
    };

    let mut wanted: Vec<u8> = held.iter().map(|row| rows[*row as usize]).collect();
    test(&values.encoded, &mut wanted)?;
    rows.fill(0);

    for (row, wanted) in held.iter().zip(wanted) {
        rows[*row as usize] = wanted;
    }

    Ok(())
}

/// Clears the flag of every value of a plain page that holds no needle of `search`.
///
/// The search runs over the page as it is, lengths and all, so that it starts once for the page
/// and not once for every value; a hit that touches a length is no hit of a value.
fn retain_holding(bytes: &[u8], search: &Search, wanted: &mut [u8]) -> Result<()> {
    let mut scratch = Vec::new();
    let left = wanted
        .iter()
        .map(|wanted| usize::from(*wanted))
        .sum::<usize>();

    if left * SPARSE < wanted.len() {
        let mut texts = Texts::new(bytes);

        for wanted in wanted {
            let text = texts.advance()?;

            if *wanted == 1 && !search.holds(text, &mut scratch) {
                *wanted = 0;
            }
        }

        return Ok(());
    }

    let haystack = search.folded(bytes, &mut scratch);
    let mut texts = Texts::new(bytes);
    let mut value = 0;
    let mut position = 0;

    while value < wanted.len() {
        let Some((start, length)) = haystack.get(position..).and_then(|rest| search.find(rest))
        else {
            break;
        };

        let at = position + start;

        // The values that end before the hit hold none.
        while value < wanted.len() && texts.end()? <= at {
            wanted[value] = 0;
            value += 1;
            texts.advance()?;
        }

        if value == wanted.len() {
            break;
        }

        let end = texts.end()?;

        if at >= texts.start() && at + length <= end {
            value += 1;
            texts.advance()?;
            position = end;
        } else {
            position = at + 1;
        }
    }

    wanted[value..].fill(0);
    Ok(())
}

/// The texts of a plain page, one after another.
pub(super) struct Texts<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Texts<'a> {
    pub(super) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    /// Where the bytes of the next text start in the page.
    fn start(&self) -> usize {
        self.at + 4
    }

    /// Where the next text ends in the page.
    fn end(&self) -> Result<usize> {
        let length = self
            .bytes
            .get(self.at..)
            .and_then(|rest| rest.first_chunk::<4>())
            .ok_or_else(|| corrupt("fewer texts than values"))?;

        let end = self.start() + u32::from_le_bytes(*length) as usize;

        if end > self.bytes.len() {
            return Err(corrupt("a text runs past its page").into());
        }

        Ok(end)
    }

    pub(super) fn advance(&mut self) -> Result<&'a [u8]> {
        let end = self.end()?;
        let text = &self.bytes[self.start()..end];
        self.at = end;

        Ok(text)
    }
}

/// Every text of a plain page, such as a dictionary.
pub(super) fn texts(bytes: &[u8]) -> Result<Vec<&[u8]>> {
    let mut all = Vec::new();
    let mut texts = Texts::new(bytes);

    while texts.at < bytes.len() {
        all.push(texts.advance()?);
    }

    Ok(all)
}

/// The integers of a plain page.
pub(super) fn integers(bytes: &[u8]) -> impl Iterator<Item = i64> {
    bytes
        .chunks_exact(8)
        .map(|value| i64::from_le_bytes(value.try_into().unwrap_or_default()))
}
