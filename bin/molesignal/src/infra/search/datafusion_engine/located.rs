// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! The rows of a small page by time, found before any of them is read. DataFusion would decode a
//! first batch of every column in every partition only to keep a hundred rows; here the columns
//! the conditions name and the row time tell which rows those are (see [`page_scan::first_rows`]),
//! and DataFusion reads these alone.
//!
//! The rows found are the first ones of all those that meet the statement's whole WHERE, with
//! every row of the same time as the last of them: whatever else the statement orders by, its page
//! is among them.

use std::{collections::HashMap, sync::Arc};

use datafusion::datasource::physical_plan::parquet::ParquetRowSelection;
use domain::storage::QueryFile;
use kernel::{
    Result,
    time::{TimeRange, TimestampMicros},
};
use object_store::ObjectStore;
use query_language::row_conditions;

use super::{
    counts::{Conditions, scanned_files},
    paging::Page,
    selection::row_selection,
    tables::collect_error,
    waves::TimeOrder,
};
use crate::infra::query::{
    page_scan::{self, First, Scan, Tally},
    parquet_table::ParquetMetadataCache,
    stats::{self, Path},
};

/// Rows of the largest page found first: the rows of a larger one take most pages anyway.
const MAX_ROWS: usize = 2_000;

/// Files to read, and the rows to read of each by its object key.
type Located = (Vec<QueryFile>, HashMap<String, ParquetRowSelection>);

pub(super) struct Locator<'a> {
    store: &'a Arc<dyn ObjectStore>,
    footers: &'a ParquetMetadataCache,
    scan: Arc<Scan>,
    first: First,
    width: usize,
}

impl<'a> Locator<'a> {
    /// `None` when the page is too large, or its statement asks for something that a scan of the
    /// encoded pages does not test.
    pub(super) fn new(
        page: &Page<'a>,
        table: &str,
        order: TimeOrder,
        window: TimeRange,
    ) -> Option<Self> {
        if order.fetch == 0 || order.fetch > MAX_ROWS {
            return None;
        }

        let conditions = row_conditions(page.sql, table)?;

        let window = TimeRange::new(
            TimestampMicros(window.start.0.max(conditions.from.unwrap_or(i64::MIN))),
            TimestampMicros(window.end.0.min(conditions.to.unwrap_or(i64::MAX))),
        );

        Some(Self {
            store: page.store,
            footers: page.engine.parquet_metadata.as_ref()?,
            scan: Conditions::from(&conditions).scan(window, Tally::Rows, page.definition)?,
            first: First {
                newest: order.descending,
                rows: order.fetch,
            },
            width: page.ctx.copied_config().target_partitions(),
        })
    }

    /// The part of `files` the page lies in, of the files in `selections` among the rows selected
    /// there; `None` when a file has a column that is not read on its pages.
    pub(super) async fn locate(
        &self,
        files: &[QueryFile],
        selections: &HashMap<String, ParquetRowSelection>,
    ) -> Result<Option<Located>> {
        let found = page_scan::first_rows(
            self.store.clone(),
            self.footers,
            scanned_files(files, self.scan.window, selections),
            &self.scan,
            self.first,
            self.width,
        )
        .await
        .map_err(collect_error)?;

        let located: Option<Located> = found.and_then(|found| {
            files
                .iter()
                .zip(found)
                .filter(|(_, rows)| !rows.is_empty())
                .map(|(file, rows)| {
                    let selection = row_selection(&rows, file.rows)?;
                    let selection = ParquetRowSelection::new(selection);

                    Some((file.clone(), (file.object_key.clone(), selection)))
                })
                .collect()
        });

        if let Some((files, _)) = &located {
            stats::path(stats::current().as_deref(), Path::Located, files.len());
        }

        Ok(located)
    }
}
