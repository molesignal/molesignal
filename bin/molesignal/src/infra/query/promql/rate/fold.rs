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

/// One sample as the functions see it.
#[derive(Clone, Copy)]
struct Sample {
    ts: i64,
    value: f64,
    metadata: MetricSampleMetadata,
}

/// The finite samples of a run, as [`Change`] counts them.
#[derive(Clone, Copy)]
struct Finite {
    first_ts: i64,
    first_value: f64,
    last_ts: i64,
    last_value: f64,
    steps: usize,
    resets: f64,
}

/// The latest sample a delta `irate` may use, with the time of the sample before it in the run.
#[derive(Clone, Copy)]
struct DeltaLast {
    sample: Sample,
    previous_ts: Option<i64>,
}

/// What the functions need of the latest run of samples with one meaning: the samples
/// [`semantic_suffix`] keeps.
#[derive(Clone, Copy)]
struct Run {
    semantics: RateSemantics,
    finite: Option<Finite>,
    delta_sum: f64,
    delta_seen: bool,
    delta_last: Option<DeltaLast>,
    previous: Option<Sample>,
    last: Sample,
}

impl Run {
    fn of(sample: Sample) -> Self {
        let semantics = RateSemantics::from_metadata(sample.metadata);

        let finite = sample.value.is_finite().then_some(Finite {
            first_ts: sample.ts,
            first_value: sample.value,
            last_ts: sample.ts,
            last_value: sample.value,
            steps: 0,
            resets: 0.0,
        });

        // The samples a DELTA `rate`, `increase` and `irate` count.
        let counted =
            sample.value.is_finite() && (!semantics.is_monotonic() || sample.value >= 0.0);

        Self {
            semantics,
            finite,
            delta_sum: if counted { sample.value } else { 0.0 },
            delta_seen: counted,
            delta_last: counted.then_some(DeltaLast {
                sample,
                previous_ts: None,
            }),
            previous: None,
            last: sample,
        }
    }

    /// This run followed by `next`, a later run with the same meaning.
    fn then(self, next: Run) -> Run {
        let counter = self.semantics.is_monotonic();

        let finite = match (self.finite, next.finite) {
            (Some(before), Some(after)) => {
                let reset = if counter && after.first_value < before.last_value {
                    before.last_value
                } else {
                    0.0
                };

                Some(Finite {
                    first_ts: before.first_ts,
                    first_value: before.first_value,
                    last_ts: after.last_ts,
                    last_value: after.last_value,
                    steps: before.steps + 1 + after.steps,
                    resets: before.resets + reset + after.resets,
                })
            }
            (before, after) => before.or(after),
        };

        let delta_last = match next.delta_last {
            Some(DeltaLast {
                sample,
                previous_ts: None,
            }) => Some(DeltaLast {
                sample,
                previous_ts: Some(self.last.ts),
            }),
            Some(later) => Some(later),
            None => self.delta_last,
        };

        Run {
            semantics: self.semantics,
            finite,
            delta_sum: self.delta_sum + next.delta_sum,
            delta_seen: self.delta_seen || next.delta_seen,
            delta_last,
            previous: next.previous.or(Some(self.last)),
            last: next.last,
        }
    }

    /// The function's value over the run, as [`rate_window_value_with_metadata`] gives it.
    fn value(&self, func: &str, window: RangeWindow) -> Option<f64> {
        let counter = self.semantics.is_monotonic();

        if self.semantics.is_delta() {
            return match func {
                "rate" | "increase" if self.delta_seen => Some(if func == "rate" {
                    self.delta_sum / window.seconds()
                } else {
                    self.delta_sum
                }),
                "irate" => {
                    let DeltaLast {
                        sample,
                        previous_ts,
                    } = self.delta_last?;

                    let start = sample
                        .metadata
                        .start_time_us()
                        .filter(|start| *start < sample.ts)
                        .or(previous_ts)?;

                    let elapsed_secs = (sample.ts - start) as f64 / 1_000_000.0;
                    Some(sample.value / elapsed_secs.max(1e-9))
                }
                _ => None,
            };
        }

        match func {
            "rate" | "increase" => {
                let finite = self.finite.filter(|finite| finite.steps > 0)?;

                let change = Change {
                    first_ts: finite.first_ts,
                    first_value: finite.first_value,
                    last_ts: finite.last_ts,
                    steps: finite.steps,
                    delta: finite.last_value - finite.first_value + finite.resets,
                };

                Some(extrapolate(&change, counter, window, func == "rate"))
            }
            "irate" => {
                let previous = self.previous?;
                let pair = [
                    (previous.ts, previous.value),
                    (self.last.ts, self.last.value),
                ];
                let change = Change::of(&pair, counter)?;
                Some(change.delta / change.seconds())
            }
            _ => None,
        }
    }
}

/// Samples of a series that follow each other in time, from `first_ts` to the last sample of the
/// run.
#[derive(Clone, Copy)]
struct Segment {
    first_ts: i64,
    /// Whether every sample has the run's meaning: a later segment that does joins the run of an
    /// earlier one.
    uniform: bool,
    run: Run,
}

impl Segment {
    fn of(sample: Sample) -> Self {
        Self {
            first_ts: sample.ts,
            uniform: true,
            run: Run::of(sample),
        }
    }

    fn last_ts(&self) -> i64 {
        self.run.last.ts
    }

    /// This segment followed by `next`, which starts after it ends.
    fn then(self, next: Segment) -> Segment {
        let joins = next.uniform && next.run.semantics == self.run.semantics;

        Segment {
            first_ts: self.first_ts,
            uniform: joins && self.uniform,
            run: if joins {
                self.run.then(next.run)
            } else {
                next.run
            },
        }
    }

    /// The segment of cumulative samples read newest first, those of one time next to each other;
    /// a sample is left out when the one read after it has the same time, `next` being the time
    /// read after the last. `None` when no sample is left, and the time of a sample out of order
    /// as the error.
    fn of_run(
        times: &[i64],
        values: &[f64],
        next: i64,
        metadata: MetricSampleMetadata,
    ) -> Option<std::result::Result<Segment, i64>> {
        let semantics = RateSemantics::from_metadata(metadata);
        let counter = semantics.is_monotonic();
        let followers = times.iter().skip(1).chain([&next]);

        let mut last: Option<Sample> = None;
        let mut previous: Option<Sample> = None;
        let mut first_ts = next;
        let mut finite: Option<Finite> = None;

        for ((&ts, &value), &after) in times.iter().zip(values).zip(followers) {
            if after >= ts {
                if after > ts {
                    return Some(Err(after));
                }

                continue;
            }

            first_ts = ts;

            if previous.is_none() {
                let sample = Sample {
                    ts,
                    value,
                    metadata,
                };

                match last {
                    None => last = Some(sample),
                    Some(_) => previous = Some(sample),
                }
            }

            if !value.is_finite() {
                continue;
            }

            match &mut finite {
                Some(finite) => {
                    if counter && finite.first_value < value {
                        finite.resets += value;
                    }

                    finite.first_ts = ts;
                    finite.first_value = value;
                    finite.steps += 1;
                }
                None => {
                    finite = Some(Finite {
                        first_ts: ts,
                        first_value: value,
                        last_ts: ts,
                        last_value: value,
                        steps: 0,
                        resets: 0.0,
                    });
                }
            }
        }

        // What a DELTA function counts stays empty: a cumulative one never reads it.
        Some(Ok(Segment {
            first_ts,
            uniform: true,
            run: Run {
                semantics,
                finite,
                delta_sum: 0.0,
                delta_seen: false,
                delta_last: None,
                previous,
                last: last?,
            },
        }))
    }

    /// `sample` added before the segment or after it, or `None` when it falls inside.
    fn with(segment: Option<Segment>, sample: Sample) -> Option<Segment> {
        let Some(segment) = segment else {
            return Some(Segment::of(sample));
        };

        if sample.ts > segment.last_ts() {
            Some(segment.then(Segment::of(sample)))
        } else if sample.ts < segment.first_ts {
            Some(Segment::of(sample).then(segment))
        } else {
            None
        }
    }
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
