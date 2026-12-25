// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! A file opened for a scan: the columns it needs, and the runs its rows are cut into.

use std::{ops::Range, sync::Arc};

use object_store::path::Path;
use parquet::{
    basic::Type as PhysicalType,
    file::{metadata::ParquetMetaData, page_index::column_index::ColumnIndexMetaData},
};

use super::{
    Scan, ScannedFile, Tally,
    column::Column,
    condition::{Proof, Test},
    tally::Bars,
};
use crate::infra::{
    query::{
        parquet_table::timestamp_column,
        scan::morsels::{MIN_MORSEL_ROWS, cut_at},
    },
    storage::arrow_schema::TS_COL,
};

/// A condition on a column of a file.
pub(super) struct Condition {
    pub(super) column: usize,
    pub(super) test: Test,
}

/// What the rows of a file are counted by, its columns found.
pub(super) enum By {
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
    pub(super) path: Path,
    pub(super) footer: Arc<ParquetMetaData>,
    /// Ordered as they are tested.
    pub(super) conditions: Vec<Condition>,
    pub(super) by: By,
    /// The only rows that may pass, when something else has told already, in ascending order.
    selected: Option<Vec<Range<usize>>>,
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
            let mut next = 0;
            let mut selected = Vec::new();

            for run in selection.iter() {
                let rows = next..next + run.row_count;
                next = rows.end;

                if !run.skip {
                    selected.push(rows);
                }
            }

            selected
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

    /// The rows of the file in runs of about [`MIN_MORSEL_ROWS`], without the runs that the page index
    /// or the selection rules out as a whole.
    pub(super) fn runs(&self) -> Vec<Run> {
        if self.barren {
            return Vec::new();
        }

        let mut runs = Vec::new();
        let mut first = 0;

        for (group, row_group) in self.footer.row_groups().iter().enumerate() {
            let rows = usize::try_from(row_group.num_rows()).unwrap_or(0);

            let tested: Vec<(Column<'_>, &Test)> = self
                .conditions
                .iter()
                .filter_map(|condition| {
                    let column = Column::new(&self.footer, group, condition.column)?;
                    Some((column, &condition.test))
                })
                .collect();

            // The last condition reads the most: units that start where its pages do share none.
            let cut = match tested.last() {
                Some((column, _)) => {
                    cut_at(0..rows, MIN_MORSEL_ROWS, column.page_starts(&(0..rows)))
                }
                None => cut_at(0..rows, MIN_MORSEL_ROWS, (0..rows).step_by(MIN_MORSEL_ROWS)),
            };

            // No page index says what a text holds.
            let refuted = |rows: &Range<usize>| {
                tested
                    .iter()
                    .filter(|(_, test)| !test.searches())
                    .any(|(column, test)| {
                        column
                            .pages_of(rows)
                            .into_iter()
                            .all(|(page, _)| test.proof(column, page) == Proof::None)
                    })
            };

            runs.extend(
                cut.into_iter()
                    .filter(|rows| {
                        self.selects(first + rows.start..first + rows.end) && !refuted(rows)
                    })
                    .map(|rows| Run { group, first, rows }),
            );
            first += rows;
        }

        runs
    }

    /// Only some rows may pass, see [`Self::selected_in`].
    pub(super) fn selective(&self) -> bool {
        self.selected.is_some()
    }

    /// Some of `rows`, counted in the file, may pass as far as the selection says.
    fn selects(&self, rows: Range<usize>) -> bool {
        !self.selective() || self.selected_in(rows).next().is_some()
    }

    /// The runs of the selection that reach into `rows`, all counted in the file; none without a
    /// selection.
    pub(super) fn selected_in(&self, rows: Range<usize>) -> impl Iterator<Item = &Range<usize>> {
        let selected = self.selected.as_deref().unwrap_or_default();
        let next = selected.partition_point(|run| run.end <= rows.start);

        selected[next..]
            .iter()
            .take_while(move |run| run.start < rows.end)
    }

    /// The latest time a row of `run` may have, or the earliest one when not `latest`, as the page
    /// index tells; `None` when it does not.
    pub(super) fn bound(&self, run: &Run, time: usize, latest: bool) -> Option<i64> {
        let column = Column::new(&self.footer, run.group, time)?;

        let bounds = column.pages_of(&run.rows).into_iter().map(|(page, _)| {
            let (ColumnIndexMetaData::INT64(index), true) = column.statistics(page)? else {
                return None;
            };

            match latest {
                true => index.max_value(page).copied(),
                false => index.min_value(page).copied(),
            }
        });

        let bounds = bounds.collect::<Option<Vec<i64>>>()?.into_iter();

        match latest {
            true => bounds.max(),
            false => bounds.min(),
        }
    }

    /// The column of the row time, when it can be read here.
    pub(super) fn time(&self) -> Option<usize> {
        let time = timestamp_column(&self.footer)?;

        (0..self.footer.num_row_groups())
            .all(|group| Column::new(&self.footer, group, time).is_some())
            .then_some(time)
    }
}

/// Rows of one row group, not looked at yet.
pub(super) struct Run {
    pub(super) group: usize,
    /// Rows of the file before the row group.
    pub(super) first: usize,
    /// Counted in the row group.
    pub(super) rows: Range<usize>,
}

/// `runs` of one file with neighbours put together, as long as no run gets more than `most` rows.
pub(super) fn joined(runs: Vec<Run>, most: usize) -> Vec<Run> {
    let mut joined: Vec<Run> = Vec::new();

    for run in runs {
        match joined.last_mut() {
            Some(last)
                if last.group == run.group
                    && last.rows.end == run.rows.start
                    && last.rows.len() + run.rows.len() <= most =>
            {
                last.rows.end = run.rows.end;
            }
            _ => joined.push(run),
        }
    }

    joined
}
