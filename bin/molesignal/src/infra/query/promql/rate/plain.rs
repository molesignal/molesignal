// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Whether a counter's samples are plain, their times strictly in order and their values all
//! finite, and where it resets, in one pass. The pass goes a few samples at a time: the checks of
//! a block have no branch, so they are vectorized, and only a block where the counter falls is
//! walked again for its resets, which keep the order they are added in. Three passes, one of them
//! branching on every sample, were most of the time a fold spent on a run.

/// Samples a block checks at once.
const BLOCK: usize = 16;

/// The resets of samples read newest first, the value before each fall added from the newest:
/// `None` when the times are not strictly decreasing or a value is not finite. A run that is not
/// `monotonic` adds no resets.
pub(super) fn newest_first_resets(times: &[i64], values: &[f64], monotonic: bool) -> Option<f64> {
    let pairs = times.len().checked_sub(1)?;
    let (mut ordered, mut finite, mut resets) = (true, true, 0.0);
    let mut at = 0;

    while at < pairs {
        let end = (at + BLOCK).min(pairs);
        let (times, values) = (&times[at..=end], &values[at..=end]);
        let (mut block_ordered, mut block_finite, mut falls) = (true, true, false);

        for ((newer, older), (newer_value, older_value)) in times
            .iter()
            .zip(&times[1..])
            .zip(values.iter().zip(&values[1..]))
        {
            block_ordered &= older < newer;
            block_finite &= newer_value.is_finite();
            falls |= newer_value < older_value;
        }

        ordered &= block_ordered;
        finite &= block_finite;

        if falls && monotonic {
            for (newer, older) in values.iter().zip(&values[1..]) {
                if newer < older {
                    resets += *older;
                }
            }
        }

        at = end;
    }

    finite &= values[pairs].is_finite();
    (ordered && finite).then_some(resets)
}

/// The places of the samples followed by a smaller one, of samples in order of time: `None` when
/// the times are not strictly increasing or a value is not finite.
pub(super) fn oldest_first_resets(samples: &[(i64, f64)]) -> Option<Vec<usize>> {
    let mut resets = Vec::new();
    resets_after(samples, 0, &mut resets).then_some(resets)
}

/// Whether samples in order of time, the first at place `offset` of its series, are plain: their
/// times strictly increasing and their values all finite. The place of each sample followed by a
/// smaller one is added to `resets`, in order; when they are not plain, some may have been added.
pub(in crate::infra::query::promql) fn resets_after(
    samples: &[(i64, f64)],
    offset: usize,
    resets: &mut Vec<usize>,
) -> bool {
    let Some(pairs) = samples.len().checked_sub(1) else {
        return true;
    };

    let (mut ordered, mut finite) = (true, true);
    let mut at = 0;

    while at < pairs {
        let end = (at + BLOCK).min(pairs);
        let block = &samples[at..=end];
        let (mut block_ordered, mut block_finite, mut falls) = (true, true, false);

        for (&(ts, value), &(next_ts, next_value)) in block.iter().zip(&block[1..]) {
            block_ordered &= ts < next_ts;
            block_finite &= value.is_finite();
            falls |= next_value < value;
        }

        ordered &= block_ordered;
        finite &= block_finite;

        if falls {
            for (place, (sample, next)) in block.iter().zip(&block[1..]).enumerate() {
                if next.1 < sample.1 {
                    resets.push(offset + at + place);
                }
            }
        }

        at = end;
    }

    ordered && finite && samples[pairs].1.is_finite()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The resets as walking every pair finds them, to the bit, for runs that cross blocks, fall
    /// in several, repeat a time or hold a value that is not finite.
    #[test]
    fn one_pass_finds_what_walking_finds() {
        let walked_newest_first = |times: &[i64], values: &[f64], monotonic: bool| {
            let plain = times.windows(2).all(|pair| pair[1] < pair[0])
                && values.iter().all(|value| value.is_finite());

            plain.then(|| {
                values
                    .windows(2)
                    .filter(|pair| monotonic && pair[0] < pair[1])
                    .fold(0.0, |resets, pair| resets + pair[1])
            })
        };

        let walked_oldest_first = |samples: &[(i64, f64)]| {
            let plain = samples.windows(2).all(|pair| pair[0].0 < pair[1].0)
                && samples.iter().all(|sample| sample.1.is_finite());

            plain.then(|| {
                samples
                    .windows(2)
                    .enumerate()
                    .filter(|(_, pair)| pair[1].1 < pair[0].1)
                    .map(|(at, _)| at)
                    .collect::<Vec<_>>()
            })
        };

        for len in [1, 2, 15, 16, 17, 33, 100] {
            let mut values: Vec<f64> = (0..len).map(|at| at as f64 * 1.5 + 0.1).collect();

            for fall in [3, 16, 17, 40] {
                if fall < len {
                    values[fall] = 0.3;
                }
            }

            let ascending: Vec<i64> = (0..len as i64).map(|at| at * 10).collect();
            let samples: Vec<(i64, f64)> = ascending.iter().copied().zip(values.clone()).collect();

            let mut repeated = samples.clone();
            repeated[len / 2].0 = repeated[len.saturating_sub(1) / 2].0;

            let mut nan = samples.clone();
            nan[len - 1].1 = f64::NAN;

            for case in [&samples, &repeated, &nan] {
                assert_eq!(
                    oldest_first_resets(case),
                    walked_oldest_first(case),
                    "{len}"
                );

                let times: Vec<i64> = case.iter().rev().map(|sample| sample.0).collect();
                let values: Vec<f64> = case.iter().rev().map(|sample| sample.1).collect();

                for monotonic in [true, false] {
                    assert_eq!(
                        newest_first_resets(&times, &values, monotonic).map(f64::to_bits),
                        walked_newest_first(&times, &values, monotonic).map(f64::to_bits),
                        "{len} {monotonic}"
                    );
                }
            }
        }

        assert_eq!(newest_first_resets(&[], &[], true), None);
        assert_eq!(oldest_first_resets(&[]), Some(Vec::new()));
    }
}
