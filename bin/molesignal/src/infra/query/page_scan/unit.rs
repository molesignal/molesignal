// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! A run of a file's rows that is scanned on its own: which of them still pass, and what those that
//! do are counted by.

use std::{ops::Range, sync::Arc};

use bytes::Bytes;
use datafusion::error::Result;
use object_store::ObjectStore;
use parquet::column::page::Page;

use super::{
    column::{Column, Pages},
    condition::{Proof, Test, by_value},
    encoding::{Encoded, corrupt, values},
    file::{By, File, Run},
    tally::{Bars, ByValue, Counted, times, value_of_page},
};

/// A run of rows of one row group.
pub(super) struct Unit {
    file: Arc<File>,
    group: usize,
    /// Rows of the file before the row group.
    first: usize,
    /// Counted in the row group.
    rows: Range<usize>,
    /// The rows that may still pass, one flag each.
    wanted: Vec<u8>,
}

impl Unit {
    /// The rows of `run` that the page index and the selection leave; `None` when they leave none.
    pub(super) fn of(file: &Arc<File>, run: Run) -> Option<Self> {
        let Run { group, first, rows } = run;

        let mut unit = Self {
            file: file.clone(),
            group,
            first,
            wanted: vec![u8::from(!file.selective()); rows.len()],
            rows,
        };

        let place = first + unit.rows.start;

        for selected in file.selected_in(place..first + unit.rows.end) {
            let start = selected.start.max(place) - place;
            let end = selected.end.min(first + unit.rows.end) - place;
            unit.wanted[start..end].fill(1);
        }

        unit.rule_out();

        unit.any().then_some(unit)
    }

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

    /// Keeps only the rows that meet every condition; `false` when none does.
    async fn meet(&mut self, store: &dyn ObjectStore) -> Result<bool> {
        let file = self.file.clone();

        for condition in &file.conditions {
            self.retain(store, condition.column, &condition.test)
                .await?;

            if !self.any() {
                return Ok(false);
            }
        }

        Ok(true)
    }

    /// The rows of the unit that pass, each with its time and its place in the file.
    pub(super) async fn timed(
        mut self,
        store: &dyn ObjectStore,
        time: usize,
    ) -> Result<Vec<(i64, u64)>> {
        let mut timed = Vec::new();

        if !self.meet(store).await? {
            return Ok(timed);
        }

        let file = self.file.clone();
        let Some(column) = Column::new(&file.footer, self.group, time) else {
            return Ok(timed);
        };

        let pages = self.pages(&column, |_, _| false);
        let mut pages = column.read(store, &file.path, pages).await?;
        let mut dictionary = None;
        let mut flags = Vec::new();

        while let Some((rows, page)) = pages.next_page()? {
            let times = page_times(&page, rows.len(), &mut pages, &mut dictionary)?;
            self.widen(&rows, &mut flags);

            let first = self.first + rows.start;
            timed.extend(
                times
                    .into_iter()
                    .zip(&flags)
                    .enumerate()
                    .filter(|(_, (_, flag))| **flag == 1)
                    .map(|(row, (time, _))| (time, (first + row) as u64)),
            );
        }

        Ok(timed)
    }

    /// The rows of the unit that pass, counted.
    pub(super) async fn count(mut self, store: &dyn ObjectStore) -> Result<Counted> {
        let mut counted = Counted::default();

        if !self.meet(store).await? {
            return Ok(counted);
        }

        let file = self.file.clone();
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
                    first: self.first,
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
            let times = page_times(&page, rows.len(), &mut pages, &mut dictionary)?;
            self.widen(&rows, &mut flags);

            if let Some(errors) = &mut errors {
                errors.widen(&rows, &mut of_errors);
            }

            bars.count(
                times.into_iter(),
                &flags,
                errors.is_some().then_some(of_errors.as_slice()),
                counted,
            );
        }

        Ok(())
    }
}

/// The time of every row of a page of the row time.
fn page_times(
    page: &Page,
    rows: usize,
    pages: &mut Pages,
    dictionary: &mut Option<Bytes>,
) -> Result<Vec<i64>> {
    let values = values(page, rows, pages.nullable)?;

    if matches!(values.encoded, Encoded::Codes(_)) && dictionary.is_none() {
        *dictionary = Some(pages.dictionary()?);
    }

    // Every row has a time: a value is its row's.
    if values.rows.is_some() {
        return Err(corrupt("a row without a time").into());
    }

    times(values.encoded, dictionary.as_deref())
}

fn flagged(flags: &[u8]) -> u64 {
    flags.iter().map(|flag| u64::from(*flag)).sum()
}
