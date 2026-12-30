// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! What a fold keeps of a series: the [`Run`] of its latest samples with one meaning, and the
//! [`Segment`] of samples that follow each other in time.

use super::*;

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
pub(super) struct Run {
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
    pub(super) fn value(&self, func: &str, window: RangeWindow) -> Option<f64> {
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
pub(super) struct Segment {
    pub(super) first_ts: i64,
    /// Whether every sample has the run's meaning: a later segment that does joins the run of an
    /// earlier one.
    uniform: bool,
    pub(super) run: Run,
}

impl Segment {
    pub(super) fn of(sample: Sample) -> Self {
        Self {
            first_ts: sample.ts,
            uniform: true,
            run: Run::of(sample),
        }
    }

    pub(super) fn last_ts(&self) -> i64 {
        self.run.last.ts
    }

    /// This segment followed by `next`, which starts after it ends.
    pub(super) fn then(self, next: Segment) -> Segment {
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
    pub(super) fn of_run(
        times: &[i64],
        values: &[f64],
        next: i64,
        metadata: MetricSampleMetadata,
    ) -> Option<std::result::Result<Segment, i64>> {
        match Self::of_plain_run(times, values, next, metadata) {
            Some(segment) => Some(Ok(segment)),
            None => Self::of_any_run(times, values, next, metadata),
        }
    }

    /// [`of_run`](Self::of_run), sample by sample.
    fn of_any_run(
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

    /// [`of_run`](Self::of_run) of a run whose times all differ and whose values are all finite,
    /// as most are: no sample is left out, so the run is its first and last samples and the resets
    /// between them, added in the order `of_run` adds them.
    fn of_plain_run(
        times: &[i64],
        values: &[f64],
        next: i64,
        metadata: MetricSampleMetadata,
    ) -> Option<Segment> {
        let (&newest, &oldest) = (times.first()?, times.last()?);

        // Checked without stopping early, so that the checks are vectorized.
        let plain = next < oldest
            && times
                .windows(2)
                .fold(true, |plain, pair| plain & (pair[1] < pair[0]))
            && values
                .iter()
                .fold(true, |plain, value| plain & value.is_finite());

        if !plain {
            return None;
        }

        let semantics = RateSemantics::from_metadata(metadata);
        let mut resets = 0.0;

        if semantics.is_monotonic() {
            for pair in values.windows(2) {
                if pair[0] < pair[1] {
                    resets += pair[1];
                }
            }
        }

        let sample = |at: usize| Sample {
            ts: times[at],
            value: values[at],
            metadata,
        };

        let last = times.len() - 1;

        Some(Segment {
            first_ts: oldest,
            uniform: true,
            run: Run {
                semantics,
                finite: Some(Finite {
                    first_ts: oldest,
                    first_value: values[last],
                    last_ts: newest,
                    last_value: values[0],
                    steps: last,
                    resets,
                }),
                delta_sum: 0.0,
                delta_seen: false,
                delta_last: None,
                previous: (last > 0).then(|| sample(1)),
                last: sample(0),
            },
        })
    }

    /// `sample` added before the segment or after it, or `None` when it falls inside.
    pub(super) fn with(segment: Option<Segment>, sample: Sample) -> Option<Segment> {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// What a run folds into, every number to the bit.
    fn parts(segment: &Segment) -> Vec<u64> {
        let run = &segment.run;
        let finite = run.finite.expect("finite samples");
        let previous = run
            .previous
            .map_or((0, 0), |sample| (sample.ts, sample.value.to_bits()));

        vec![
            segment.first_ts as u64,
            u64::from(segment.uniform),
            finite.first_ts as u64,
            finite.first_value.to_bits(),
            finite.last_ts as u64,
            finite.last_value.to_bits(),
            finite.steps as u64,
            finite.resets.to_bits(),
            previous.0 as u64,
            previous.1,
            run.last.ts as u64,
            run.last.value.to_bits(),
        ]
    }

    /// A plain run, a counter with resets or a gauge, folds as it does sample by sample; a run with
    /// a repeated time or a value that is not finite is not taken as plain.
    #[test]
    fn a_plain_run_folds_as_its_samples_do() {
        let times = [90, 80, 70, 60, 50, 40, 30];
        let values = [3.0, 9.5, 2.0, 4.0, 4.0, 0.25, 7.0];
        let gauge = MetricSampleMetadata::new(MetricTemporality::Cumulative, Some(false), None);

        for metadata in [MetricSampleMetadata::default(), gauge] {
            for len in 1..=times.len() {
                let (times, values) = (&times[..len], &values[..len]);
                let plain = Segment::of_plain_run(times, values, 10, metadata).unwrap();
                let walked = Segment::of_any_run(times, values, 10, metadata)
                    .unwrap()
                    .ok()
                    .unwrap();

                assert_eq!(parts(&plain), parts(&walked), "{len} samples");
            }
        }

        let default = MetricSampleMetadata::default();
        assert!(Segment::of_plain_run(&[30, 20], &[1.0, 2.0], 20, default).is_none());
        assert!(Segment::of_plain_run(&[30, 30], &[1.0, 2.0], 10, default).is_none());
        assert!(Segment::of_plain_run(&[30, 20], &[1.0, f64::NAN], 10, default).is_none());
        assert!(Segment::of_plain_run(&[], &[], 10, default).is_none());
    }
}
