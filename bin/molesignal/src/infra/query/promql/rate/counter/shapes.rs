// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! What `rate` and `increase` need of each step's window that the samples' times alone decide:
//! which samples it holds and how far their change is extrapolated. The series of a file mostly
//! share their times, and so do the series a task joins from the same files: this is worked out
//! once for them, and each step of each series is left with its change and one product. A day at a
//! minute's step is 1440 windows a series, each extrapolated with four divisions.

use super::*;
use crate::infra::query::promql::series::TimesOf;

/// One step's window.
#[derive(Debug, Clone, Copy)]
pub(in crate::infra::query::promql) struct Shape {
    t: i64,
    window: RangeWindow,
    /// The window's samples, `lo..hi`, two at least.
    lo: u32,
    hi: u32,
    reach: Reach,
    /// What the change is multiplied by when the counter's zero is far ([`Reach::zero_is_far`]).
    factor: f64,
}

/// The steps' windows over samples of some times, kept for the next series of the same times.
#[derive(Default)]
pub(in crate::infra::query::promql) struct StepShapes {
    /// Where the times of the samples they were worked out for come from.
    times: Vec<TimesOf>,
    /// The steps, the windows' range and whether per second they were worked out for.
    of: Option<(Steps, i64, bool)>,
    shapes: Vec<Shape>,
}

impl StepShapes {
    /// The windows of `samples`, whose times come from `times`, at `steps` over windows of
    /// `range_us`: those of the samples before, when they have the same times.
    pub(in crate::infra::query::promql) fn of(
        &mut self,
        times: &[TimesOf],
        samples: &[(i64, f64)],
        steps: Steps,
        range_us: i64,
        per_second: bool,
    ) -> &[Shape] {
        let of = Some((steps, range_us, per_second));

        if self.of != of || self.times.as_slice() != times {
            self.shapes = shapes(samples, steps, range_us, per_second);
            self.times.clear();
            self.times.extend_from_slice(times);
            self.of = of;
        }

        &self.shapes
    }
}

/// The windows of `samples` at each of `steps` that holds two samples at least.
pub(in crate::infra::query::promql) fn shapes(
    samples: &[(i64, f64)],
    steps: Steps,
    range_us: i64,
    per_second: bool,
) -> Vec<Shape> {
    let mut shapes = Vec::with_capacity(steps.count());

    each_step_window_indices(samples, steps, range_us, |t, end_us, lo, hi| {
        if hi < lo + 2 {
            return;
        }

        let window = RangeWindow { end_us, range_us };
        let reach = Reach::of(samples[lo].0, samples[hi - 1].0, hi - lo - 1, window);

        shapes.push(Shape {
            t,
            window,
            lo: lo as u32,
            hi: hi as u32,
            reach,
            factor: reach.factor(reach.to_start, window, per_second),
        });
    });

    shapes
}

impl CounterSteps<'_> {
    /// `rate`, when `per_second`, or `increase` at the steps `shapes` holds, worked out for these
    /// samples' times, as [`each_step`](Self::each_step) gives them.
    pub(in crate::infra::query::promql) fn each_shaped_step(
        &self,
        shapes: &[Shape],
        per_second: bool,
        mut visit: impl FnMut(i64, f64),
    ) {
        let resets = &*self.resets;
        let (mut from, mut to) = (0, 0);

        for shape in shapes {
            let (lo, hi) = (shape.lo as usize, shape.hi as usize);

            while from < resets.len() && resets[from] < lo {
                from += 1;
            }

            to = to.max(from);

            while to < resets.len() && resets[to] < hi - 1 {
                to += 1;
            }

            let (first_value, last_value) = (self.samples[lo].1, self.samples[hi - 1].1);
            let mut added = 0.0;

            for &at in &resets[from..to] {
                added += self.samples[at].1;
            }

            let delta = last_value - first_value + added;

            // As [`Reach::extrapolate`] works it out: a counter's zero moves the start only when
            // near.
            let value =
                match delta > 0.0 && first_value >= 0.0 {
                    true if !shape.reach.zero_is_far(delta, first_value) => shape
                        .reach
                        .extrapolate(delta, first_value, true, shape.window, per_second),
                    _ => delta * shape.factor,
                };

            visit(shape.t, value);
        }
    }
}
