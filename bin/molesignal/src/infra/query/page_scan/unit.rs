// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! A file opened for a scan, and the runs of its rows that are counted one at a time.

use std::{ops::Range, sync::Arc};

use datafusion::error::Result;
use object_store::{ObjectStore, path::Path};
use parquet::{basic::Type as PhysicalType, file::metadata::ParquetMetaData};

use super::{
    Scan, ScannedFile, Tally,
    column::Column,
    condition::{Proof, Test, by_value},
    cut,
    encoding::{Encoded, corrupt, values},
    tally::{Bars, ByValue, Counted, times, value_of_page},
};
use crate::infra::{query::parquet_table::timestamp_column, storage::arrow_schema::TS_COL};

/// A condition on a column of a file.
struct Condition {
    column: usize,
    test: Test,
}

/// What the rows of a file are counted by, its columns found.
enum By {
    Rows,
    /// `None`: the file has no such column, so no row of it holds a value.
    Values(Option<usize>),
    Bars {
        bars: Bars,
        time: usize,
        /// The level of a row, for the errors of a bar.
        level: Option<usize>,
    },
}

pub(super) struct File {
    path: Path,
    footer: Arc<ParquetMetaData>,
    /// Ordered as they are tested.
    conditions: Vec<Condition>,
    by: By,
    /// The rows that may pass, one flag each, when only some may.
    selected: Option<Vec<u8>>,
    /// No row can pass: a condition names a column the file does not have.
    barren: bool,
}

impl File {
    /// `None` when a column that `scan` names cannot be read here.
    pub(super) fn open(
        file: ScannedFile,
        footer: Arc<ParquetMetaData>,
        scan: &Scan,
    ) -> Option<Self> {
        let columns = footer.file_metadata().schema_descr().columns();

        let position = |name: &str| {
            columns
                .iter()
                .position(|column| column.path().parts() == [name])
        };

        // A file without rows has no column to look at.
        let groups = 0..footer.num_row_groups();

        let readable = |column: usize, physical_type: PhysicalType| {
            groups.clone().all(|group| {
                Column::new(&footer, group, column)
                    .is_some_and(|column| column.physical_type() == physical_type)
            })
        };

        let mut barren = false;
        let mut conditions = Vec::new();

        let equal = scan
            .equal
            .iter()
            .map(|(column, text)| (column, Test::Equal(text.as_str().into())));
        let contains = scan
            .contains
            .iter()
            .map(|(column, search)| (column, Test::Contains(search.clone())));
        let integers = scan
            .integers
            .iter()
            .map(|(column, range)| (column, Test::Within(range.clone())));

        for (name, test) in equal.chain(contains).chain(integers) {
            // Rows written before a column existed hold no value of it: they pass no test.
            let Some(column) = position(name) else {
                barren = true;
                continue;
            };

            if !readable(column, test.physical_type()) {
                return None;
            }

            conditions.push(Condition { column, test });
        }

        if !file.inside {
            conditions.push(Condition {
                column: timestamp_column(&footer)?,
                test: Test::Within(scan.window.start.0..=scan.window.end.0.checked_sub(1)?),
            });
        }

        let size = |column: usize| -> i64 {
            groups
                .clone()
                .filter_map(|group| Column::new(&footer, group, column))
                .map(|column| column.compressed_bytes())
                .sum()
        };

        // The page index settles most pages of the row time. A search reads the largest column.
        conditions.sort_by_cached_key(|condition| {
            let of_time = columns[condition.column].name() == TS_COL;
            (!of_time, condition.test.searches(), size(condition.column))
        });

        let text = |name: &str| match position(name) {
            Some(column) => readable(column, PhysicalType::BYTE_ARRAY).then_some(Some(column)),
            None => Some(None),
        };

        let by = match &scan.tally {
            Tally::Rows => By::Rows,
            Tally::Values(name) => {
                let column = text(name)?;

                let countable = column.is_none_or(|column| {
                    groups.clone().all(|group| {
                        Column::new(&footer, group, column)
                            .is_some_and(|column| column.only_codes())
                    })
                });

                if !countable {
                    return None;
                }

                By::Values(column)
            }
            Tally::Bars(bars, level) => By::Bars {
                bars: *bars,
                time: timestamp_column(&footer)
                    .filter(|column| readable(*column, PhysicalType::INT64))?,
                level: match level {
                    Some(level) => text(level)?,
                    None => None,
                },
            },
        };

        let selected = file.selection.map(|selection| {
            selection
                .iter()
                .flat_map(|run| std::iter::repeat_n(u8::from(!run.skip), run.row_count))
                .collect()
        });

        Some(Self {
            path: file.object.location,
            footer,
            conditions,
            by,
            selected,
            barren,
        })
    }

    pub(super) fn rows_left(&self) -> usize {
        match &self.selected {
            _ if self.barren => 0,
            Some(selected) => selected.iter().map(|flag| usize::from(*flag)).sum(),
            None => usize::try_from(self.footer.file_metadata().num_rows()).unwrap_or(0),
        }
    }

    /// The rows of the file in units of about `unit_rows`, without those that the page index or
    /// the selection already rules out.
    pub(super) fn units(file: &Arc<Self>, unit_rows: usize) -> Vec<Unit> {
        if file.barren {
            return Vec::new();
        }

        let mut units = Vec::new();
        let mut first = 0;

        for (group, row_group) in file.footer.row_groups().iter().enumerate() {
            let rows = usize::try_from(row_group.num_rows()).unwrap_or(0);

            // The last condition reads the most: units that start where its pages do share none.
            let widest = file
                .conditions
                .last()
                .and_then(|condition| Column::new(&file.footer, group, condition.column));

            let runs = match &widest {
                Some(column) => cut(0..rows, unit_rows, column.page_starts(&(0..rows))),
                None => cut(0..rows, unit_rows, (0..rows).step_by(unit_rows)),
            };

            units.extend(runs.into_iter().filter_map(|run| {
                let mut unit = Unit {
                    wanted: match &file.selected {
                        Some(selected) => selected
                            .get(first + run.start..first + run.end)
                            .unwrap_or_default()
                            .to_vec(),
                        None => vec![1; run.len()],
                    },
                    file: file.clone(),
                    group,
                    rows: run,
                };
                unit.wanted.resize(unit.rows.len(), 0);
                unit.rule_out();

                unit.any().then_some(unit)
            }));

            first += rows;
        }

        units
    }
}

/// A run of rows of one row group.
pub(super) struct Unit {
    file: Arc<File>,
    group: usize,
    /// Counted in the row group.
    rows: Range<usize>,
    /// The rows that may still pass, one flag each.
    wanted: Vec<u8>,
}

impl Unit {
    fn any(&self) -> bool {
        memchr::memchr(1, &self.wanted).is_some()
    }

    /// The flags of the rows of a page that lie in this unit.
    fn flags(&mut self, page: &Range<usize>) -> &mut [u8] {
        let start = page.start.max(self.rows.start) - self.rows.start;
        let end = page.end.min(self.rows.end) - self.rows.start;

        &mut self.wanted[start..end]
    }

    /// Gives up the rows of every page that the page index proves to fail a condition.
    fn rule_out(&mut self) {
        let file = self.file.clone();

        for condition in &file.conditions {
            let Some(column) = Column::new(&file.footer, self.group, condition.column) else {
                continue;
            };

            for (page, rows) in column.pages_of(&self.rows) {
                if condition.test.proof(&column, page) == Proof::None {
                    self.flags(&rows).fill(0);
                }
            }
        }
    }

    /// The pages of `column` that hold a row still wanted, except those `settled` answers for.
    fn pages(
        &mut self,
        column: &Column<'_>,
        mut settled: impl FnMut(usize, &[u8]) -> bool,
    ) -> Vec<(usize, Range<usize>)> {
        let mut pages = column.pages_of(&self.rows);

        pages.retain(|(page, rows)| {
            let flags = self.flags(rows);
            memchr::memchr(1, flags).is_some() && !settled(*page, flags)
        });

        pages
    }

    /// The rows of the unit that pass, counted.
    pub(super) async fn count(mut self, store: &dyn ObjectStore) -> Result<Counted> {
        let file = self.file.clone();
        let mut counted = Counted::default();

        for condition in &file.conditions {
            self.retain(store, condition.column, &condition.test)
                .await?;

            if !self.any() {
                return Ok(counted);
            }
        }

        counted.rows = flagged(&self.wanted);

        match &file.by {
            By::Rows => {}
            By::Values(None) => counted.nulls = counted.rows,
            By::Values(Some(column)) => self.by_value(store, *column, &mut counted).await?,
            By::Bars { bars, time, level } => {
                self.by_bar(store, *bars, *time, *level, &mut counted)
                    .await?;
            }
        }

        Ok(counted)
    }

    /// Keeps only the rows whose value of `column` passes `test`.
    async fn retain(&mut self, store: &dyn ObjectStore, column: usize, test: &Test) -> Result<()> {
        let file = self.file.clone();
        let Some(column) = Column::new(&file.footer, self.group, column) else {
            return Ok(());
        };

        let pages = self.pages(&column, |page, _| test.proof(&column, page) == Proof::All);

        if pages.is_empty() {
            return Ok(());
        }

        let mut pages = column.read(store, &file.path, pages).await?;
        let mut passing: Option<Vec<u8>> = None;
        let mut flags = Vec::new();

        while let Some((rows, page)) = pages.next_page()? {
            let values = values(&page, rows.len(), pages.nullable)?;

            if matches!(values.encoded, Encoded::Codes(_)) && passing.is_none() {
                passing = Some(test.passing(&pages.dictionary()?)?);
            }

            let within = self.widen(&rows, &mut flags);

            by_value(&values, &mut flags, |encoded, wanted| {
                test.retain(encoded, passing.as_deref().unwrap_or_default(), wanted)
            })?;

            self.flags(&rows).copy_from_slice(&flags[within]);
        }

        Ok(())
    }

    /// Fills `flags` with one flag for each row of a page, those outside the unit unwanted, and
    /// tells where the unit's are.
    fn widen(&mut self, page: &Range<usize>, flags: &mut Vec<u8>) -> Range<usize> {
        let start = self.rows.start.saturating_sub(page.start);
        let held = self.flags(page);

        flags.clear();
        flags.resize(page.len(), 0);
        flags[start..start + held.len()].copy_from_slice(held);

        start..start + held.len()
    }

    async fn by_value(
        &mut self,
        store: &dyn ObjectStore,
        column: usize,
        counted: &mut Counted,
    ) -> Result<()> {
        let file = self.file.clone();
        let Some(column) = Column::new(&file.footer, self.group, column) else {
            return Ok(());
        };

        let mut settled = Vec::new();

        let pages = self.pages(&column, |page, flags| {
            let value = value_of_page(&column, page);
            settled.extend(value.map(|value| (value, flagged(flags))));
            value.is_some()
        });

        for (value, rows) in settled {
            ByValue::add_page(value, rows, counted)?;
        }

        if pages.is_empty() {
            return Ok(());
        }

        let mut pages = column.read(store, &file.path, pages).await?;
        let mut by_value = ByValue::default();
        let mut flags = Vec::new();

        while let Some((rows, page)) = pages.next_page()? {
            let values = values(&page, rows.len(), pages.nullable)?;

            self.widen(&rows, &mut flags);
            by_value.count(&values, &flags, counted)?;
        }

        by_value.finish(pages.dictionary().ok().as_deref(), counted)
    }

    async fn by_bar(
        &mut self,
        store: &dyn ObjectStore,
        bars: Bars,
        time: usize,
        level: Option<usize>,
        counted: &mut Counted,
    ) -> Result<()> {
        let file = self.file.clone();

        // The errors are the rows that pass one more condition.
        let mut errors = match level {
            Some(level) => {
                let mut errors = Unit {
                    file: file.clone(),
                    group: self.group,
                    rows: self.rows.clone(),
                    wanted: self.wanted.clone(),
                };
                errors.retain(store, level, &Test::Word("ERROR")).await?;

                Some(errors)
            }
            None => None,
        };

        let Some(column) = Column::new(&file.footer, self.group, time) else {
            return Ok(());
        };

        let mut settled = Vec::new();

        let mut pages = self.pages(&column, |_, _| false);
        pages.retain(|(page, rows)| {
            let bar = bars.of_page(&column, *page);
            settled.extend(bar.map(|bar| (bar, rows.clone())));
            bar.is_none()
        });

        for (bar, rows) in settled {
            let into = counted.bars.entry(bar).or_default();
            into.0 += flagged(self.flags(&rows));
            into.1 += errors
                .as_mut()
                .map_or(0, |errors| flagged(errors.flags(&rows)));
        }

        if pages.is_empty() {
            return Ok(());
        }

        let mut pages = column.read(store, &file.path, pages).await?;
        let mut dictionary = None;
        let mut flags = Vec::new();
        let mut of_errors = Vec::new();

        while let Some((rows, page)) = pages.next_page()? {
            let values = values(&page, rows.len(), pages.nullable)?;

            if matches!(values.encoded, Encoded::Codes(_)) && dictionary.is_none() {
                dictionary = Some(pages.dictionary()?);
            }

            if values.rows.is_some() {
                return Err(corrupt("a row without a time").into());
            }

            self.widen(&rows, &mut flags);

            if let Some(errors) = &mut errors {
                errors.widen(&rows, &mut of_errors);
            }

            // Every row has a time: a value is its row's.
            bars.count(
                times(&values.encoded, dictionary.as_deref())?.into_iter(),
                &flags,
                errors.is_some().then_some(of_errors.as_slice()),
                counted,
            );
        }

        Ok(())
    }
}

fn flagged(flags: &[u8]) -> u64 {
    flags.iter().map(|flag| u64::from(*flag)).sum()
}
