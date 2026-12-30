// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Instant `rate`, `increase` and `irate` of a range selector, folded series by series while the
//! selector is read instead of after every sample of the window is held: a day of every bucket
//! of a histogram is a hundred million samples, while the functions need a few numbers of each.
//!
//! The functions need a series' samples in time order. A file keeps each series' rows together,
//! newest first, so what one file gives a series folds into a [`Segment`] as it is read, each
//! sample joining its front. A scan reads the files in the order of their first times, so the next
//! file's first time bounds every sample still to come: a file's segment before that bound joins
//! what was folded, while a sample after it is held until the bound passes it. Compacted hours,
//! which do not overlap, are folded holding nothing; the files of the hour still being written,
//! which overlap, hold only their own samples until the files after them have been read. A time
//! read twice keeps the value read last, as when the window is held whole. A sample that cannot be
//! placed in time order, which a read past its bound would give, cannot be folded: the scan gives
//! up and the query reads the window whole, as before.

use super::*;

mod segment;

use segment::Segment;

/// One sample as the functions see it.
#[derive(Clone, Copy)]
struct Sample {
    ts: i64,
    value: f64,
    metadata: MetricSampleMetadata,
}

/// One series folded for `rate`, `increase` and `irate` as a selector is read.
#[derive(Default)]
struct RateFold {
    /// The samples folded: every one before the bound of the last file read.
    folded: Option<Segment>,
    /// What the file being read gave before its bound. A file keeps a series' rows newest first,
    /// so its samples join the front; rows in time order join the back.
    open: Option<Segment>,
    /// The sample read last before the bound, not in `open` yet: a row read after it with the
    /// same time replaces it.
    pending: Option<Sample>,
    /// Samples a later file may still come before, in the order they were read.
    held: Vec<Sample>,
    unordered: bool,
}

impl RateFold {
    fn refuse(&mut self, ts: i64) {
        tracing::debug!(
            ts,
            "promql fold read a sample it cannot place in time order"
        );
        self.unordered = true;
    }

    /// Adds a sample of the file being read to its segment.
    fn open_with(&mut self, sample: Sample) {
        match Segment::with(self.open, sample) {
            Some(open) => self.open = Some(open),
            None => self.refuse(sample.ts),
        }
    }

    /// Folds a segment that comes after everything folded.
    fn fold_in(&mut self, segment: Segment) {
        self.folded = match self.folded {
            Some(folded) if segment.first_ts <= folded.last_ts() => {
                self.refuse(segment.first_ts);
                return;
            }
            Some(folded) => Some(folded.then(segment)),
            None => Some(segment),
        };
    }

    /// The function's value over the window, or `None` where it has none.
    fn value(&self, func: &str, window: RangeWindow) -> Option<f64> {
        self.folded?.run.value(func, window)
    }
}

impl SeriesSink for RateFold {
    const MATERIALIZES: bool = false;
    // A fold and its labels take about as much memory as four samples.
    const SERIES_COST: usize = 4;

    fn push(
        &mut self,
        (ts, value): (i64, f64),
        metadata: MetricSampleMetadata,
        bound: i64,
    ) -> usize {
        let sample = Sample {
            ts,
            value,
            metadata,
        };

        // Once a sample is held, the ones read after it are too: they are sorted together.
        if !self.held.is_empty() || ts >= bound {
            if let Some(pending) = self.pending.take() {
                self.open_with(pending);
            }

            self.held.push(sample);
            return 1;
        }

        match self.pending {
            Some(pending) if ts == pending.ts => {}
            Some(pending) => self.open_with(pending),
            None => {}
        }

        self.pending = Some(sample);
        0
    }

    /// A run comes newest first. The samples of one time next to each other keep the one read
    /// last, and the oldest of the run waits as `pending`: the next run may repeat its time.
    fn push_run(
        &mut self,
        times: &[i64],
        values: &[f64],
        metadata: MetricSampleMetadata,
        bound: i64,
    ) -> usize {
        let Some(newest) = times.first() else {
            return 0;
        };

        let semantics = RateSemantics::from_metadata(metadata);

        if *newest >= bound || !self.held.is_empty() || semantics.is_delta() {
            return times
                .iter()
                .zip(values)
                .map(|(time, value)| self.push((*time, *value), metadata, bound))
                .sum();
        }

        if let Some(pending) = self.pending.take()
            && pending.ts != *newest
        {
            self.open_with(pending);
        }

        let last = times.len() - 1;

        self.pending = Some(Sample {
            ts: times[last],
            value: values[last],
            metadata,
        });

        match Segment::of_run(&times[..last], &values[..last], times[last], metadata) {
            Some(Ok(segment)) => match self.open {
                Some(open) if segment.last_ts() < open.first_ts => {
                    self.open = Some(segment.then(open));
                }
                Some(_) => self.refuse(segment.first_ts),
                None => self.open = Some(segment),
            },
            Some(Err(ts)) => self.refuse(ts),
            None => {}
        }

        0
    }

    fn held(&self) -> usize {
        self.held.len()
    }

    fn seal(&mut self, bound: i64) -> Option<usize> {
        if let Some(pending) = self.pending.take() {
            self.open_with(pending);
        }

        if let Some(open) = self.open.take() {
            self.fold_in(open);
        }

        let held_before = self.held.len();

        if !self.held.is_empty() {
            // A stable sort keeps the order read among samples of one time: the last one stays.
            self.held.sort_by_key(|sample| sample.ts);

            let held = std::mem::take(&mut self.held);
            let mut later = Vec::new();

            for (index, sample) in held.iter().enumerate() {
                if held.get(index + 1).is_some_and(|next| next.ts == sample.ts) {
                    continue;
                }

                if sample.ts < bound {
                    self.fold_in(Segment::of(*sample));
                } else {
                    later.push(*sample);
                }
            }

            self.held = later;
        }

        (!self.unordered).then(|| held_before - self.held.len())
    }

    fn then(&mut self, later: Self) -> bool {
        debug_assert!(later.pending.is_none() && later.open.is_none() && later.held.is_empty());

        self.unordered |= later.unordered;

        if let Some(segment) = later.folded {
            self.fold_in(segment);
        }

        !self.unordered
    }
}

impl PromQLEngine {
    /// The instant `rate`, `increase` or `irate` of a range selector, folded as it is read; `None`
    /// when its samples cannot be folded, and the caller reads them whole. `kept` is as for
    /// [`scan`](Self::scan).
    pub(in crate::infra::query::promql) async fn fold_rate(
        &self,
        func: &str,
        ms: &MatrixSelector,
        at_us: i64,
        req: &QueryRequest,
        kept: Option<&[String]>,
    ) -> Result<Option<InstantVector>> {
        let Some(series) = self
            .scan::<RateFold>(&ms.vs, ms.range, at_us, req, kept)
            .await?
        else {
            tracing::debug!(
                func,
                "promql samples out of time order; reading the window whole"
            );
            return Ok(None);
        };

        let window = RangeWindow::new(effective_eval_time(&ms.vs, at_us, req), ms.range);

        let items = series
            .into_iter()
            .filter_map(|(labels, fold)| fold.value(func, window).map(|value| (labels, value)))
            .collect();

        Ok(Some(InstantVector { items }))
    }
}

#[cfg(test)]
mod tests;
