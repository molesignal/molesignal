// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! What can answer a statement that only counts rows.

use domain::{query::QueryRequest, stream::StreamDefinition};
use query_language::PlainCount;

use super::{
    Answers, Counted,
    fields::{contained, exact, ranged},
    minutes,
    scanned::Conditions,
    window::narrowed,
};
use crate::infra::query::scan::pages::Tally;

/// `count` as it is counted in the files of the stream of `definition`; `None` when only
/// DataFusion can. `has_pruner`: the index archives can be asked.
pub(super) fn plan(
    count: PlainCount,
    req: &QueryRequest,
    definition: Option<&StreamDefinition>,
    has_pruner: bool,
) -> Option<Counted> {
    let window = narrowed(req, count.from, count.to);

    let conditions = Conditions {
        filters: &count.filters,
        contains: &count.contains,
        holding: &count.holding,
        ranges: &count.ranges,
    };

    let scan = conditions.scan(window, Tally::Rows, definition);

    let answers = Answers {
        index: has_pruner
            && conditions.indexable()
            && definition.is_some_and(|definition| {
                exact(&count.filters, definition)
                    && contained(&count.contains, definition)
                    && ranged(&count.ranges, definition)
            }),
        // Without conditions too: the Catalog's row counts, and the minute counts of
        // files the window cuts.
        minutes: conditions.equalities() && minutes::answerable(&count.filters, definition),
    };

    let unconditioned = conditions.equalities() && count.filters.is_empty();

    (answers.any() || scan.is_some()).then(|| Counted::Rows {
        unconditioned,
        window,
        filters: count.filters,
        contains: count.contains,
        ranges: count.ranges,
        answers,
        scan,
        rows: 0,
    })
}
