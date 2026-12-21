// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Runs of samples of one series, as a file with a series index gives them: whose samples they
//! are is known before they are read, so a run goes to its series as two slices.

use std::ops::Range;

use super::*;
use crate::infra::storage::series_index::{SeriesIndex, SeriesSemantics};

impl<S: SeriesSink> SeriesBuilder<'_, S> {
    /// Gives `series` of `index` the samples of `rows`, newest first, that fall in the window and
    /// hold a value.
    pub(in crate::infra::query::promql) fn push_run(
        &mut self,
        index: &Arc<SeriesIndex>,
        series: usize,
        times: &TimestampMicrosecondArray,
        values: &Float64Array,
        rows: Range<usize>,
    ) -> Result<()> {
        let run_times = &times.values()[rows.clone()];
        let newest = run_times.partition_point(|time| *time > self.end_us);
        let oldest = run_times.partition_point(|time| *time > self.start_us);

        if newest >= oldest {
            return Ok(());
        }

        let kept = rows.start + newest..rows.start + oldest;

        let monotonic = match index.semantics(series) {
            SeriesSemantics::UpDown => Some(false),
            _ => None,
        };

        let metadata = MetricSampleMetadata::new(MetricTemporality::Cumulative, monotonic, None);
        let bound = self.bound;

        if values.null_count() == 0 {
            let sink = self.sink_of(index, series);

            let added = sink.push_run(
                &times.values()[kept.clone()],
                &values.values()[kept],
                metadata,
                bound,
            );

            return self.added(added);
        }

        // Rows without a value, such as exemplars, are kept with the series they belong to.
        let mut held = 0;

        for row in kept.filter(|row| values.is_valid(*row)) {
            let sample = (times.value(row), values.value(row));

            held += self.sink_of(index, series).push(sample, metadata, bound);
        }

        self.added(held)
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
