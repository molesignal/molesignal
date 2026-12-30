// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! `rate` and `increase` of a counter at every step of a range query without walking each step's
//! window: the window's first and last samples give the change, and the counter's resets inside it,
//! found once for the whole series, are added up. A day at a step of a minute over samples ten
//! seconds apart is 1440 windows of 30 samples each, every sample visited 30 times otherwise.

use super::*;

/// What `rate` and `increase` need of a series whose samples are all finite, in strictly increasing
/// time and with no metadata, so cumulative counter samples: most series are.
pub(in crate::infra::query::promql) struct CounterSteps<'a> {
    samples: &'a [(i64, f64)],
    /// The place of every sample followed by a smaller one.
    resets: Vec<usize>,
}

impl<'a> CounterSteps<'a> {
    pub(in crate::infra::query::promql) fn of(series: &'a Series) -> Option<Self> {
        let samples = series.samples.as_slice();

        // Checked without stopping at the first sample that fails, so that each check is a loop
        // without a branch, which the compiler vectorizes: almost every series passes.
        let plain = series.sample_metadata.is_empty()
            && samples
                .iter()
                .fold(true, |plain, (_, value)| plain & value.is_finite())
            && samples
                .windows(2)
                .fold(true, |plain, pair| plain & (pair[0].0 < pair[1].0));

        if !plain {
            return None;
        }

        let resets = samples
            .windows(2)
            .enumerate()
            .filter(|(_, pair)| pair[1].1 < pair[0].1)
            .map(|(at, _)| at)
            .collect();

        Some(Self { samples, resets })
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

        Some(
            self.change(lo, hi)
                .map(|change| extrapolate(&change, true, window, per_second)),
        )
    }

    /// The change of the samples `lo..hi` as [`Change::of`] counts it, the resets added in the
    /// same order: adding only the samples before a reset adds the same as adding every pair.
    fn change(&self, lo: usize, hi: usize) -> Option<Change> {
        if hi < lo + 2 {
            return None;
        }

        let (first_ts, first_value) = self.samples[lo];
        let (last_ts, last_value) = self.samples[hi - 1];
        let from = self.resets.partition_point(|&at| at < lo);
        let to = self.resets.partition_point(|&at| at < hi - 1);
        let mut resets = 0.0;

        for &at in &self.resets[from..to] {
            resets += self.samples[at].1;
        }

        Some(Change {
            first_ts,
            first_value,
            last_ts,
            steps: hi - lo - 1,
            delta: last_value - first_value + resets,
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
