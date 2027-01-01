// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Runs of samples of one series, as a file with a series index gives them: whose samples they
//! are is known before they are read, so a run goes to its series as two slices.

use std::ops::Range;

use super::*;
use crate::infra::storage::series_index::{SeriesIndex, SeriesSemantics};

/// The values a run of samples is pushed from, with the rows of the run among them.
#[derive(Clone, Copy)]
pub(in crate::infra::query::promql) enum RunValues<'a> {
    /// Every row holds a value.
    Dense(&'a [f64]),
    /// Some rows may hold none.
    Arrow(&'a Float64Array),
}

impl RunValues<'_> {
    pub(in crate::infra::query::promql) fn len(&self) -> usize {
        match self {
            Self::Dense(values) => values.len(),
            Self::Arrow(values) => values.len(),
        }
    }
}

/// The times of a run of samples, newest first.
#[derive(Clone, Copy)]
pub(in crate::infra::query::promql) enum RunTimes<'a> {
    /// Those the series index holds for the series, from its time at place `from`.
    Indexed { times: &'a [i64], from: usize },
    /// Those read from the file's time column.
    Read(&'a [i64]),
}

impl<'a> RunTimes<'a> {
    fn times(self) -> &'a [i64] {
        match self {
            Self::Indexed { times, .. } | Self::Read(times) => times,
        }
    }
}

impl<S: SeriesSink> SeriesBuilder<'_, S> {
    /// Says that the next run pushed holds the samples at `times`, newest first, all the rows of
    /// its series the file holds for the scan: those in the window are made room for at once.
    pub(in crate::infra::query::promql) fn expect_run(&mut self, times: &[i64]) {
        let newest = times.partition_point(|time| *time > self.end_us);
        let oldest = times.partition_point(|time| *time > self.start_us);

        self.expected = oldest.saturating_sub(newest);
    }

    /// Gives `series` of `index` the samples at `run`, newest first, that fall in the window and
    /// hold a value; `rows` are their places in `values`.
    pub(in crate::infra::query::promql) fn push_run(
        &mut self,
        index: &Arc<SeriesIndex>,
        series: usize,
        run: RunTimes<'_>,
        values: RunValues<'_>,
        rows: Range<usize>,
    ) -> Result<()> {
        let times = run.times();
        let mut expected = std::mem::take(&mut self.expected);
        let newest = times.partition_point(|time| *time > self.end_us);
        let oldest = times.partition_point(|time| *time > self.start_us);

        if newest >= oldest {
            return Ok(());
        }

        let times = &times[newest..oldest];
        let kept = rows.start + newest..rows.start + oldest;

        let monotonic = match index.semantics(series) {
            SeriesSemantics::UpDown => Some(false),
            _ => None,
        };

        let metadata = MetricSampleMetadata::new(MetricTemporality::Cumulative, monotonic, None);
        let bound = self.bound;

        let values = match values {
            RunValues::Dense(values) => values,
            RunValues::Arrow(values) if values.null_count() == 0 => values.values(),
            RunValues::Arrow(values) => {
                // Rows without a value, such as exemplars, are kept with the series they belong to.
                let mut held = 0;

                for (row, time) in kept.zip(times).filter(|(row, _)| values.is_valid(*row)) {
                    let sample = (*time, values.value(row));
                    let sink = self.sink_of(index, series);

                    sink.reserve(std::mem::take(&mut expected));
                    held += sink.push(sample, metadata, bound);
                }

                return self.added(held);
            }
        };

        let sink = self.sink_of(index, series);
        sink.reserve(expected);

        let added = match run {
            RunTimes::Indexed { from, .. } => sink.push_indexed(
                index,
                series,
                from + newest..from + oldest,
                &values[kept],
                metadata,
                bound,
            ),
            RunTimes::Read(_) => sink.push_run(times, &values[kept], metadata, bound),
        };

        self.added(added)
    }

    /// The sink of a series of `index`, made when its first sample arrives.
    fn sink_of(&mut self, index: &Arc<SeriesIndex>, series: usize) -> &mut S {
        let key = index.key(series);

        let place = match self.last {
            Some((last, place)) if last == key => place,
            _ => self.place_of(key, || SeriesLabels::Indexed(index.clone(), series)),
        };

        self.last = Some((key, place));
        &mut self.series[place].sink
    }
}
