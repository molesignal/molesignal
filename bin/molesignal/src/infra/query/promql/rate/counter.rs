// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! `rate` and `increase` of a counter at every step of a range query without walking each step's
//! window: the window's first and last samples give the change, and the counter's resets inside it,
//! found once for the whole series, are added up. A day at a step of a minute over samples ten
//! seconds apart is 1440 windows of 30 samples each, every sample visited 30 times otherwise.

use std::{borrow::Cow, ops::Range};

use super::*;

mod shapes;

pub(in crate::infra::query::promql) use shapes::StepShapes;

/// What `rate` and `increase` need of a series whose samples are all finite, in strictly increasing
/// time and with no metadata, so cumulative counter samples: most series are.
pub(in crate::infra::query::promql) struct CounterSteps<'a> {
    samples: &'a [(i64, f64)],
    /// The place of every sample followed by a smaller one.
    resets: Cow<'a, [usize]>,
}

impl<'a> CounterSteps<'a> {
    pub(in crate::infra::query::promql) fn of(series: &'a Series) -> Option<Self> {
        let samples = series.samples.as_slice();

        if !series.sample_metadata.is_empty() {
            return None;
        }

        let resets = plain::oldest_first_resets(samples)?;

        Some(Self {
            samples,
            resets: Cow::Owned(resets),
        })
    }

    /// The steps of `series`, a plain counter whose resets are found already, at `resets`.
    pub(in crate::infra::query::promql) fn with(series: &'a Series, resets: &'a [usize]) -> Self {
        debug_assert!(series.sample_metadata.is_empty());

        Self {
            samples: &series.samples,
            resets: Cow::Borrowed(resets),
        }
    }

    /// `func` of the samples `lo..hi`, with the window ending at `window.end_us`; `None` for a
    /// function other than `rate` and `increase`.
    pub(in crate::infra::query::promql) fn value(
        &self,
        func: &str,
        lo: usize,
        hi: usize,
        window: RangeWindow,
    ) -> Option<Option<f64>> {
        let per_second = match func {
            "rate" => true,
            "increase" => false,
            _ => return None,
        };

        let resets = self.resets.partition_point(|&at| at < lo)
            ..self.resets.partition_point(|&at| at < hi.saturating_sub(1));

        Some(
            self.change(lo, hi, resets)
                .map(|change| extrapolate(&change, true, window, per_second)),
        )
    }

    /// `rate`, when `per_second`, or `increase` at every step, over windows of `range_us`: each
    /// step that has a value is visited with it, as [`Window::each_step`] visits them. The resets
    /// inside each window are found by walking forward with the window, not searched for.
    pub(in crate::infra::query::promql) fn each_step(
        &self,
        per_second: bool,
        steps: Steps,
        range_us: i64,
        mut visit: impl FnMut(i64, f64),
    ) {
        let resets = &*self.resets;
        let (mut from, mut to) = (0, 0);

        each_step_window_indices(self.samples, steps, range_us, |t, end, lo, hi| {
            while from < resets.len() && resets[from] < lo {
                from += 1;
            }

            to = to.max(from);

            while to < resets.len() && resets[to] < hi.saturating_sub(1) {
                to += 1;
            }

            let window = RangeWindow {
                end_us: end,
                range_us,
            };

            if let Some(change) = self.change(lo, hi, from..to) {
                visit(t, extrapolate(&change, true, window, per_second));
            }
        });
    }

    /// The change of the samples `lo..hi` as [`Change::of`] counts it, the resets among them, those
    /// at places `resets` of the list, added in the same order: adding only the samples before a
    /// reset adds the same as adding every pair.
    #[inline(always)]
    fn change(&self, lo: usize, hi: usize, resets: Range<usize>) -> Option<Change> {
        if hi < lo + 2 {
            return None;
        }

        let (first_ts, first_value) = self.samples[lo];
        let (last_ts, last_value) = self.samples[hi - 1];
        let mut added = 0.0;

        for &at in &self.resets[resets] {
            added += self.samples[at].1;
        }

        Some(Change {
            first_ts,
            first_value,
            last_ts,
            steps: hi - lo - 1,
            delta: last_value - first_value + added,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn series(samples: &[(i64, f64)]) -> Series {
        Series {
            labels: LabelSet::new(),
            samples: samples.to_vec(),
            sample_metadata: Vec::new(),
        }
    }

    /// Every window of a counter with resets, a repeated value and a lone sample gives what walking
    /// the window gives, to the bit.
    #[test]
    fn a_window_gives_what_walking_it_gives() {
        let samples = [
            (10, 1.0),
            (20, 4.0),
            (30, 4.0),
            (40, 2.0),
            (50, 9.5),
            (60, 0.25),
            (70, 3.0),
            (80, 7.0),
        ];

        let series = series(&samples);
        let counter = CounterSteps::of(&series).unwrap();

        for lo in 0..samples.len() {
            for hi in lo..=samples.len() {
                for (func, end) in [("rate", 85), ("increase", 120)] {
                    let window = RangeWindow {
                        end_us: end,
                        range_us: 100,
                    };

                    let walked =
                        rate_window_value_with_metadata(func, &samples[lo..hi], &[], window);

                    assert_eq!(
                        counter
                            .value(func, lo, hi, window)
                            .unwrap()
                            .map(f64::to_bits),
                        walked.map(f64::to_bits),
                        "{func} of {lo}..{hi}"
                    );
                }
            }
        }

        assert!(
            counter
                .value(
                    "irate",
                    0,
                    2,
                    RangeWindow {
                        end_us: 20,
                        range_us: 20
                    }
                )
                .is_none()
        );
    }

    /// Every step of a counter that resets gives what walking the step's window gives, to the bit,
    /// and a step whose window holds fewer than two samples gives nothing; resets found already
    /// give the same.
    #[test]
    fn every_step_gives_what_walking_its_window_gives() {
        let samples = (0..200_i64)
            .map(|at| (at * 10 + at % 3, (at % 37) as f64 * 1.5 + (at % 5) as f64))
            .collect::<Vec<_>>();

        let series = series(&samples);
        let counter = CounterSteps::of(&series).unwrap();
        let resets = counter.resets.to_vec();
        let given = CounterSteps::with(&series, &resets);

        assert!(resets.len() > 5);

        for (func, per_second) in [("rate", true), ("increase", false)] {
            for (step_us, range_us) in [(25, 60), (7, 100), (100, 15), (3, 2_500)] {
                let steps = Steps::new(-50, 2_100, step_us);
                let (mut fast, mut again, mut walked) = (Vec::new(), Vec::new(), Vec::new());

                counter.each_step(per_second, steps, range_us, |t, value| {
                    fast.push((t, value.to_bits()));
                });

                given.each_step(per_second, steps, range_us, |t, value| {
                    again.push((t, value.to_bits()));
                });

                each_step_window_indices(&samples, steps, range_us, |t, end_us, lo, hi| {
                    let window = RangeWindow { end_us, range_us };

                    if let Some(value) =
                        rate_window_value_with_metadata(func, &samples[lo..hi], &[], window)
                    {
                        walked.push((t, value.to_bits()));
                    }
                });

                assert!(walked.len() > 2, "{func} {step_us} {range_us}");
                assert_eq!(fast, walked, "{func} {step_us} {range_us}");
                assert_eq!(again, walked, "{func} {step_us} {range_us}");
            }
        }
    }

    /// The windows of some times worked out once give every counter at those times what its own
    /// steps give, to the bit: counters that reset, that start near zero, so that the zero moves
    /// where the change is extended to, and that are tiny or huge.
    #[test]
    fn shaped_steps_give_what_each_step_gives() {
        let times = (0..400_i64).map(|at| at * 15 + at % 4).collect::<Vec<_>>();

        for (start, scale) in [
            (0.0, 1.0),
            (1e9, 0.5),
            (2.0, 3.0),
            (0.0, 1e-300),
            (0.0, 1e300),
        ] {
            let samples = times
                .iter()
                .enumerate()
                .map(|(at, time)| {
                    let at = at as f64;
                    (*time, start + scale * (at % 97.0) * 2.0 + scale * at)
                })
                .collect::<Vec<_>>();

            let series = series(&samples);
            let counter = CounterSteps::of(&series).unwrap();

            for (per_second, step_us, range_us) in
                [(true, 60, 300), (false, 7, 45), (true, 100, 20)]
            {
                let steps = Steps::new(-100, 6_100, step_us);
                let shapes = shapes::shapes(&samples, steps, range_us, per_second);
                let (mut shaped, mut stepped) = (Vec::new(), Vec::new());

                counter.each_shaped_step(&shapes, per_second, |t, value| {
                    shaped.push((t, value.to_bits()));
                });

                counter.each_step(per_second, steps, range_us, |t, value| {
                    stepped.push((t, value.to_bits()));
                });

                assert!(stepped.len() > 2, "{start} {scale} {step_us} {range_us}");
                assert_eq!(shaped, stepped, "{start} {scale} {step_us} {range_us}");
            }
        }
    }

    /// A series with a value that is not finite, a time read twice or metadata is walked.
    #[test]
    fn only_plain_series_are_taken() {
        assert!(CounterSteps::of(&series(&[(1, 1.0), (2, f64::NAN)])).is_none());
        assert!(CounterSteps::of(&series(&[(1, 1.0), (1, 2.0)])).is_none());

        let mut with_metadata = series(&[(1, 1.0), (2, 2.0)]);
        with_metadata.sample_metadata = vec![MetricSampleMetadata::default(); 2];
        assert!(CounterSteps::of(&with_metadata).is_none());
    }
}
