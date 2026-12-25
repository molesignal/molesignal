// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Counting the files that neither the index nor the minute counts answered for on their Parquet
//! pages (see [`page_scan`]), so that DataFusion decodes no rows for a count.

use std::{collections::HashMap, ops::Bound, sync::Arc};

use datafusion::datasource::physical_plan::parquet::ParquetRowSelection;
use domain::{
    storage::QueryFile,
    stream::{FieldType, StreamDefinition},
};
use kernel::{Result, time::TimeRange};
use object_store::{ObjectStore, path::Path};
use query_language::{Number, NumberRange, RowConditions};

use super::{Counted, window::within};
use crate::infra::{
    query::{
        contains::Search,
        page_scan::{self, Bars, Scan, ScannedFile, Tally},
        parquet_table::ParquetMetadataCache,
        stats::{self, Path as StatsPath},
    },
    search::datafusion_engine::tables::collect_error,
};

/// The conditions of a statement, as it gives them.
pub(in crate::infra::search::datafusion_engine) struct Conditions<'a> {
    pub(super) filters: &'a [(String, String)],
    /// Texts a column holds in any case, in lower case.
    pub(super) contains: &'a [(String, String)],
    /// Texts a column holds as they are written.
    pub(super) holding: &'a [(String, String)],
    pub(super) ranges: &'a [(String, NumberRange)],
}

impl<'a> From<&'a RowConditions> for Conditions<'a> {
    fn from(conditions: &'a RowConditions) -> Self {
        Self {
            filters: &conditions.filters,
            contains: &conditions.contains,
            holding: &conditions.holding,
            ranges: &conditions.ranges,
        }
    }
}

impl Conditions<'_> {
    /// Nothing is asked that only a scan can answer.
    pub(super) fn indexable(&self) -> bool {
        self.holding.is_empty()
    }

    /// Only equalities are asked for, all that minute counts answer.
    pub(super) fn equalities(&self) -> bool {
        self.contains.is_empty() && self.holding.is_empty() && self.ranges.is_empty()
    }

    /// The scan that counts the rows in `window` meeting the conditions by `tally`; `None` when a
    /// column is not one that pages can be read for.
    pub(in crate::infra::search::datafusion_engine) fn scan(
        &self,
        window: TimeRange,
        tally: Tally,
        definition: Option<&StreamDefinition>,
    ) -> Option<Arc<Scan>> {
        let fields = &definition?.schema.fields;

        let is = |column: &str, data_type: FieldType| {
            fields.iter().any(|field| {
                field.name == column && !field.encrypted && field.data_type == data_type
            })
        };

        let by_text = match &tally {
            Tally::Values(column) => is(column, FieldType::Utf8),
            Tally::Bars(_, Some(level)) => is(level, FieldType::Utf8),
            Tally::Rows | Tally::Bars(_, None) => true,
        };

        let texts = self
            .filters
            .iter()
            .chain(self.contains)
            .chain(self.holding)
            .all(|(column, _)| is(column, FieldType::Utf8));

        // Without regard to case, only ASCII folds the way a page is searched.
        let folds = self.contains.iter().all(|(_, text)| text.is_ascii());

        if !by_text || !texts || !folds {
            return None;
        }

        let search = |(column, text): &(String, String), fold: bool| {
            let search = Search::new(std::slice::from_ref(text), fold).ok()?;
            Some((column.clone(), Arc::new(search)))
        };

        Some(Arc::new(Scan {
            window,
            equal: self.filters.to_vec(),
            contains: self
                .contains
                .iter()
                .map(|condition| search(condition, true))
                .chain(
                    self.holding
                        .iter()
                        .map(|condition| search(condition, false)),
                )
                .collect::<Option<_>>()?,
            integers: self
                .ranges
                .iter()
                .map(|(column, range)| {
                    is(column, FieldType::Int64)
                        .then(|| integers(range))
                        .flatten()
                        .map(|range| (column.clone(), range))
                })
                .collect::<Option<_>>()?,
            tally,
        }))
    }
}

/// The integers in `range`, both ends included; `None` when an end is not an integer, or when it
/// leaves none because no integer lies past it.
fn integers(range: &NumberRange) -> Option<std::ops::RangeInclusive<i64>> {
    let integer = |number: Number| match number {
        Number::Integer(integer) => Some(integer),
        Number::Decimal(_) => None,
    };

    let start = match range.lower {
        Bound::Unbounded => i64::MIN,
        Bound::Included(number) => integer(number)?,
        Bound::Excluded(number) => integer(number)?.checked_add(1)?,
    };

    let end = match range.upper {
        Bound::Unbounded => i64::MAX,
        Bound::Included(number) => integer(number)?,
        Bound::Excluded(number) => integer(number)?.checked_sub(1)?,
    };

    Some(start..=end)
}

impl Counted {
    /// The scan that counts what neither the index nor the minute counts answered.
    fn scanning(&self) -> Option<&Arc<Scan>> {
        match self {
            Self::Rows { scan, .. } | Self::Bars { scan, .. } | Self::Groups { scan, .. } => {
                scan.as_ref()
            }
            Self::Values { .. } | Self::Summary { .. } | Self::Sum(_) => None,
        }
    }

    /// Counts `files` on their pages, of the files in `selections` only the rows selected there;
    /// returns those that DataFusion still has to read. At most `width` partitions take part.
    pub(in crate::infra::search::datafusion_engine) async fn scan(
        &mut self,
        store: &Arc<dyn ObjectStore>,
        footers: Option<&ParquetMetadataCache>,
        files: Vec<QueryFile>,
        selections: &HashMap<String, ParquetRowSelection>,
        width: usize,
    ) -> Result<Vec<QueryFile>> {
        let (Some(scan), Some(footers)) = (self.scanning().cloned(), footers) else {
            return Ok(files);
        };

        if files.is_empty() {
            return Ok(files);
        }

        let scanned = scanned_files(&files, scan.window, selections);

        let (found, taken) = page_scan::count(store.clone(), footers, scanned, &scan, width)
            .await
            .map_err(collect_error)?;

        self.add_scanned(found, taken.contains(&true));

        let counted = taken.iter().filter(|taken| **taken).count();
        stats::path(stats::current().as_deref(), StatsPath::PageScan, counted);

        Ok(files
            .into_iter()
            .zip(taken)
            .filter_map(|(file, taken)| (!taken).then_some(file))
            .collect())
    }

    fn add_scanned(&mut self, found: page_scan::Counted, any: bool) {
        match self {
            Self::Rows { rows, .. } => *rows += found.rows,
            Self::Bars {
                query,
                key,
                bars,
                counted,
                ..
            } => {
                for (index, (total, errors)) in found.bars {
                    let tally = bars.entry(key.of(index, query.width)).or_default();
                    tally.total += total;
                    tally.errors += errors;
                }

                *counted |= any;
            }
            Self::Groups {
                counts,
                nulls,
                counted,
                ..
            } => {
                for (value, rows) in found.values {
                    *counts.entry(value).or_default() += rows;
                }

                *nulls += found.nulls;
                *counted |= any;
            }
            Self::Values { .. } | Self::Summary { .. } | Self::Sum(_) => {}
        }
    }
}

/// `files` as a scan of `window` takes them; of the files in `selections` it looks only at the rows
/// selected there.
pub(in crate::infra::search::datafusion_engine) fn scanned_files(
    files: &[QueryFile],
    window: TimeRange,
    selections: &HashMap<String, ParquetRowSelection>,
) -> Vec<ScannedFile> {
    files
        .iter()
        .map(|file| ScannedFile {
            object: object_store::ObjectMeta {
                location: Path::from(file.object_key.as_str()),
                last_modified: Default::default(),
                size: file.size_bytes,
                e_tag: None,
                version: None,
            },
            inside: within(window, file.time_range),
            selection: selections
                .get(&file.object_key)
                .map(|selection| selection.selection().clone()),
        })
        .collect()
}

/// The bars of a histogram, as a scan counts them.
pub(super) fn by_bars(origin: i64, width: i64, errors: Option<&String>) -> Tally {
    Tally::Bars(Bars { origin, width }, errors.cloned())
}
