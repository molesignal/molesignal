// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! The functions of a range selector's window, `rate` and the like, `*_over_time`, `delta` and the
//! like, and a bare selector's latest sample, evaluated at every step of a range query one series
//! after another, whether the steps are cached ([`incremental`](super::incremental)) or not.

use super::*;

/// A function of the samples of one window of a series.
#[derive(Debug, Clone, Copy)]
pub(super) enum Window {
    /// `rate`, `increase` and `irate`.
    Rate(&'static str),
    /// `avg_over_time` and the others of that name.
    OverTime {
        func: &'static str,
        quantile: Option<f64>,
    },
    /// `delta`, `deriv`, `predict_linear` and the other functions of [`range_vector_value`].
    Range {
        func: &'static str,
        params: RangeFuncParams,
    },
    /// A bare selector's latest sample, within the staleness lookback.
    Latest,
}

impl Window {
    /// The window function `call` names, with its range-vector argument and the fingerprint of
    /// its steps in the range cache; `None` for any other function.
    pub(super) fn of_call(call: &Call) -> Result<Option<(Self, &Expr, String)>> {
        let name = call.func.name;

        if is_rate_function(name) {
            return Ok(Some((
                Self::Rate(name),
                expr_arg(&call.args, 0, name)?,
                name.to_string(),
            )));
        }

        if is_over_time_function(name) {
            let (quantile, matrix) = over_time_args(name, &call.args)?;

            return Ok(Some((
                Self::OverTime {
                    func: name,
                    quantile,
                },
                expr_arg(&call.args, matrix, name)?,
                format!("{name}|q={quantile:?}"),
            )));
        }

        if is_range_vector_function(name) {
            let params = range_vector_args(name, &call.args)?;

            let key = format!(
                "{name}|pt={}|sf={}|tf={}",
                params.predict_t, params.hw_sf, params.hw_tf
            );

            return Ok(Some((
                Self::Range { func: name, params },
                expr_arg(&call.args, 0, name)?,
                key,
            )));
        }

        Ok(None)
    }

    /// What the function finds once in a series to evaluate its steps: where a counter resets,
    /// for `rate` and `increase`.
    pub(super) fn prepare(self, series: &Series) -> Option<CounterSteps<'_>> {
        match self {
            Self::Rate(_) => CounterSteps::of(series),
            _ => None,
        }
    }

    /// The value at step `t` of the window of `series` that holds its samples `lo..hi`.
    pub(super) fn value(
        self,
        counter: Option<&CounterSteps<'_>>,
        series: &Series,
        t: i64,
        window: RangeWindow,
        lo: usize,
        hi: usize,
    ) -> Option<f64> {
        let samples = &series.samples[lo..hi];

        match self {
            Self::Rate(func) => {
                if let Some(value) = counter.and_then(|counter| counter.value(func, lo, hi, window))
                {
                    return value;
                }

                rate_window_value_with_metadata(
                    func,
                    samples,
                    series.metadata_slice(lo, hi),
                    window,
                )
            }
            Self::OverTime { func, quantile } => apply_over_time_value(func, quantile, samples),
            // `t`, the step, is the origin of `predict_linear`'s regression, as in Prometheus.
            Self::Range { func, params } => range_vector_value(func, samples, t, window, params),
            Self::Latest => samples.last().map(|(_, value)| *value),
        }
    }

    /// The function at every step of `series`, over windows of `range_us`: the step and the value.
    pub(super) fn each_step(
        self,
        series: &Series,
        steps: Steps,
        range_us: i64,
        mut visit: impl FnMut(i64, f64),
    ) {
        let counter = self.prepare(series);

        each_step_window_indices(&series.samples, steps, range_us, |t, end, lo, hi| {
            let window = RangeWindow {
                end_us: end,
                range_us,
            };

            if let Some(value) = self.value(counter.as_ref(), series, t, window, lo, hi) {
                visit(t, value);
            }
        });
    }
}

/// The microseconds of a selector's range, one at least.
pub(super) fn range_micros(range: Duration) -> i64 {
    (range.as_micros() as i64).max(1)
}

/// `window` at every step of every series, over windows of `range_us`.
pub(super) fn window_range(
    window: Window,
    series: Vec<Series>,
    range_us: i64,
    steps: Steps,
) -> RangeVector {
    let mut points = Vec::new();

    for s in &series {
        let labels = Arc::new(s.labels.clone());

        window.each_step(s, steps, range_us, |ts_us, value| {
            points.push(RangePoint {
                ts_us,
                labels: labels.clone(),
                value,
            });
        });
    }

    RangeVector { points }
}
