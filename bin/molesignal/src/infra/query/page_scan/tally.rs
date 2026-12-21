// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! What the rows that pass are counted by: nothing, the values of a column, or bars of time.

use std::collections::{BTreeMap, HashMap};

use datafusion::error::Result;
use parquet::file::page_index::column_index::ColumnIndexMetaData;

use super::{
    column::Column,
    condition::{Texts, integers, texts},
    encoding::{Encoded, Values, corrupt},
};

/// The rows of a scan that passed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Counted {
    pub rows: u64,
    /// By the value of the column asked for, when one was.
    pub values: HashMap<String, u64>,
    /// Rows without a value of that column.
    pub nulls: u64,
    /// By bar: every row, and those of the bar's errors.
    pub bars: BTreeMap<i64, (u64, u64)>,
}

impl Counted {
    pub(super) fn add(&mut self, other: Self) {
        self.rows += other.rows;
        self.nulls += other.nulls;

        for (value, rows) in other.values {
            *self.values.entry(value).or_default() += rows;
        }

        for (bar, (rows, errors)) in other.bars {
            let into = self.bars.entry(bar).or_default();
            into.0 += rows;
            into.1 += errors;
        }
    }

    fn add_value(&mut self, value: &[u8], rows: u64) -> Result<()> {
        let value = std::str::from_utf8(value).map_err(|_| corrupt("a text that is not UTF-8"))?;

        match self.values.get_mut(value) {
            Some(into) => *into += rows,
            None => {
                self.values.insert(value.to_owned(), rows);
            }
        }

        Ok(())
    }
}

/// Bars of time, `width` microseconds each: a row falls in the bar `(time - origin) / width`,
/// divided as integers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Bars {
    pub origin: i64,
    pub width: i64,
}

impl Bars {
    fn of(self, time: i64) -> i64 {
        (time - self.origin) / self.width
    }

    /// The bar that every row of `page` falls in, when the page index proves there is one.
    pub(super) fn of_page(self, column: &Column<'_>, page: usize) -> Option<i64> {
        let (ColumnIndexMetaData::INT64(index), true) = column.statistics(page)? else {
            return None;
        };

        let first = self.of(*index.min_value(page)?);

        (first == self.of(*index.max_value(page)?)).then_some(first)
    }

    /// Counts the rows flagged in `wanted` by the bars of their `times`, and the bars' errors, the
    /// rows flagged in `errors`.
    pub(super) fn count(
        self,
        times: impl Iterator<Item = i64>,
        wanted: &[u8],
        errors: Option<&[u8]>,
        into: &mut Counted,
    ) {
        // Rows of a bar lie together: the bar is worked out once for each run of them.
        let mut bar = 0;
        let mut span = 0..0;
        let mut run = (0_u64, 0_u64);

        for (row, (time, wanted)) in times.zip(wanted).enumerate() {
            if *wanted == 0 {
                continue;
            }

            if !span.contains(&time) {
                add_run(into, bar, run);
                run = (0, 0);
                bar = self.of(time);

                // The bar 0 takes the times on both sides of the origin.
                let start = self.origin + bar * self.width;
                span = match bar {
                    0 => start - self.width + 1..start + self.width,
                    bar if bar < 0 => start - self.width + 1..start + 1,
                    _ => start..start + self.width,
                };
            }

            run.0 += 1;
            run.1 += errors.map_or(0, |errors| u64::from(errors[row]));
        }

        add_run(into, bar, run);
    }
}

fn add_run(into: &mut Counted, bar: i64, (rows, errors): (u64, u64)) {
    if rows > 0 {
        let bar = into.bars.entry(bar).or_default();
        bar.0 += rows;
        bar.1 += errors;
    }
}

/// The value every row of `page` holds, when the page index proves there is one: its bounds may be
/// shorter than the values they stand for, but equal ones are the value itself.
pub(super) fn value_of_page<'a>(column: &Column<'a>, page: usize) -> Option<&'a [u8]> {
    let (ColumnIndexMetaData::BYTE_ARRAY(index), true) = column.statistics(page)? else {
        return None;
    };

    let min = index.min_value(page)?;
    (min == index.max_value(page)?).then_some(min)
}

/// Counts rows by the values of a text column, page after page of one row group.
#[derive(Default)]
pub(super) struct ByValue {
    by_code: Vec<u64>,
}

impl ByValue {
    /// Counts the rows of a page flagged in `rows`, those without a value apart.
    pub(super) fn count(
        &mut self,
        values: &Values<'_>,
        rows: &[u8],
        into: &mut Counted,
    ) -> Result<()> {
        let flagged = |value: usize| match &values.rows {
            Some(held) => rows[held[value] as usize],
            None => rows[value],
        };

        let count = values.rows.as_ref().map_or(rows.len(), Vec::len);
        let mut counted = 0;

        match &values.encoded {
            Encoded::Codes(codes) => {
                for (value, code) in codes.iter().take(count).enumerate() {
                    let code = *code as usize;

                    if code >= self.by_code.len() {
                        self.by_code.resize(code + 1, 0);
                    }

                    let flag = u64::from(flagged(value));
                    self.by_code[code] += flag;
                    counted += flag;
                }
            }
            Encoded::Plain(bytes) => {
                let mut texts = Texts::new(bytes);

                for value in 0..count {
                    let text = texts.advance()?;

                    if flagged(value) == 1 {
                        into.add_value(text, 1)?;
                        counted += 1;
                    }
                }
            }
            Encoded::Integers(_) => return Err(corrupt("integers in a text column").into()),
        }

        into.nulls += rows.iter().map(|flag| u64::from(*flag)).sum::<u64>() - counted;
        Ok(())
    }

    pub(super) fn add_page(value: &[u8], rows: u64, into: &mut Counted) -> Result<()> {
        into.add_value(value, rows)
    }

    /// Names the values counted by their codes.
    pub(super) fn finish(self, dictionary: Option<&[u8]>, into: &mut Counted) -> Result<()> {
        if self.by_code.iter().all(|rows| *rows == 0) {
            return Ok(());
        }

        let names = texts(dictionary.ok_or_else(|| corrupt("codes without a dictionary"))?)?;

        for (code, rows) in self.by_code.into_iter().enumerate() {
            if rows > 0 {
                let name = names
                    .get(code)
                    .ok_or_else(|| corrupt("a code past the dictionary"))?;
                into.add_value(name, rows)?;
            }
        }

        Ok(())
    }
}

/// The time of each value of a page of the row time.
pub(super) fn times(encoded: Encoded<'_>, dictionary: Option<&[u8]>) -> Result<Vec<i64>> {
    match encoded {
        Encoded::Integers(times) => Ok(times),
        Encoded::Plain(bytes) => Ok(integers(bytes).collect()),
        Encoded::Codes(codes) => {
            let values: Vec<i64> =
                integers(dictionary.ok_or_else(|| corrupt("codes without a dictionary"))?)
                    .collect();

            codes
                .iter()
                .map(|code| {
                    values
                        .get(*code as usize)
                        .copied()
                        .ok_or_else(|| corrupt("a code past the dictionary").into())
                })
                .collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bars_divide_as_integers_on_both_sides_of_the_origin() {
        let bars = Bars {
            origin: 100,
            width: 10,
        };
        let times = [75, 90, 91, 99, 100, 109, 110, 125];
        let errors = [1, 0, 1, 0, 1, 0, 0, 1];
        let mut counted = Counted::default();

        bars.count(times.into_iter(), &[1; 8], Some(&errors), &mut counted);

        let mut expected: BTreeMap<i64, (u64, u64)> = BTreeMap::new();
        for (time, error) in times.iter().zip(errors) {
            let bar = expected.entry((time - 100) / 10).or_default();
            bar.0 += 1;
            bar.1 += u64::from(error);
        }

        assert_eq!(counted.bars, expected);
    }
}
