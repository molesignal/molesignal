// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Files folded on their own, then joined in time order: what a scan does with files whose
//! samples follow each other, so that each file is decoded and folded on a thread of its own.

use super::*;

/// One series a file folded on its own: its key, its labels and its sealed sink.
pub(in crate::infra::query::promql) type Keyed<S> = (String, LabelSet, S);

impl<S: SeriesSink> SeriesBuilder<'_, S> {
    /// The series folded from one file read on its own, each sealed, or `None` when a series of
    /// it could not be folded.
    pub(in crate::infra::query::promql) fn sealed(mut self) -> Option<Vec<Keyed<S>>> {
        self.seal(i64::MAX)?;

        let mut series = self.series.into_iter().map(Some).collect::<Vec<_>>();

        Some(
            self.by_key
                .into_iter()
                .filter_map(|(key, index)| {
                    let (labels, sink) = series[index].take()?;
                    Some((key, labels, sink))
                })
                .collect(),
        )
    }

    /// Joins what a file folded on its own gave ([`sealed`](Self::sealed)), a file whose samples
    /// all come after every sample joined so far. Returns the samples' worth of memory its new
    /// series take, or `None` when a series can no longer be folded.
    pub(in crate::infra::query::promql) fn absorb(&mut self, file: Vec<Keyed<S>>) -> Option<usize> {
        let before = self.total;

        for (key, labels, sink) in file {
            match self.by_key.get(&key) {
                Some(&index) => {
                    if !self.series[index].1.then(sink) {
                        return None;
                    }
                }
                None => {
                    self.series.push((labels, sink));
                    self.total += S::SERIES_COST;
                    self.by_key.insert(key, self.series.len() - 1);
                }
            }
        }

        // The keys joined here were never built by `push`: the next row builds its own.
        self.last_index = None;
        Some(self.total - before)
    }
}
