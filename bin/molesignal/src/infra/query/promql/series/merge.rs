// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Files folded on their own, then joined in file order: each file, or a piece of one, is decoded
//! and folded by a task of its own.

use super::*;

impl<S: SeriesSink> SeriesBuilder<'_, S> {
    /// The series read from one file on its own, each sealed, or `None` when a series of it could
    /// not be folded.
    pub(in crate::infra::query::promql) fn sealed(mut self) -> Option<Vec<Keyed<S>>> {
        self.seal(i64::MAX)?;
        Some(self.series)
    }

    /// The samples' worth of memory the series hold besides their own cost, such as the samples a
    /// fold holds until the files read after them have been read.
    pub(in crate::infra::query::promql) fn held(&self) -> usize {
        self.series.iter().map(|series| series.sink.held()).sum()
    }

    /// Joins what a file read on its own gave ([`sealed`](Self::sealed)). Files are joined in
    /// order, and for a sink that folds, every sample of a file comes after those joined before.
    /// Returns the samples' worth of memory it took, or `None` when a series can no longer be
    /// folded.
    pub(in crate::infra::query::promql) fn absorb(
        &mut self,
        file: Vec<Keyed<S>>,
    ) -> Result<Option<usize>> {
        let before = self.total;

        for Keyed { key, labels, sink } in file {
            let held = sink.held();
            let place = self.place_of(key, || labels);

            if !self.series[place].sink.then(sink) {
                return Ok(None);
            }

            self.added(held)?;
        }

        Ok(Some(self.total - before))
    }
}
