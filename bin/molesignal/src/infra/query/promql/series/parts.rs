// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! A series' samples kept as the files gave them, one part a file, and joined only once all are
//! read: joining each file as it came grew the series' samples a file at a time, copying them
//! each time it grew, on the one thread that gathers the files.

use super::*;

/// The samples of one series, a [`Series`] for each file or batch that gave some.
#[derive(Default)]
pub(in crate::infra::query::promql) struct SeriesParts {
    parts: Vec<Series>,
}

impl SeriesParts {
    /// The series with `labels`, its parts joined in the order read and then finished as
    /// [`Series::finish`] does: sorted by time, a time read twice keeping the value read last.
    pub(in crate::infra::query::promql) fn joined(mut self, labels: LabelSet) -> Series {
        let mut series = match self.parts.len() {
            0 => Series::default(),
            1 => self.parts.pop().unwrap_or_default(),
            _ => join(self.parts),
        };

        series.labels = labels;
        series.finish();
        series
    }

    fn last(&mut self) -> &mut Series {
        if self.parts.is_empty() {
            self.parts.push(Series::default());
        }

        let last = self.parts.len() - 1;
        &mut self.parts[last]
    }
}

/// The parts' samples one after another, in one allocation of the size they take.
fn join(parts: Vec<Series>) -> Series {
    let total = parts.iter().map(|part| part.samples.len()).sum();
    let metadata = parts.iter().any(|part| !part.sample_metadata.is_empty());

    let mut series = Series {
        samples: Vec::with_capacity(total),
        sample_metadata: Vec::with_capacity(if metadata { total } else { 0 }),
        ..Series::default()
    };

    for part in parts {
        // A part's metadata is empty, meaning the default for every sample, or one per sample.
        if metadata {
            match part.sample_metadata.is_empty() {
                true => series.sample_metadata.resize(
                    series.samples.len() + part.samples.len(),
                    MetricSampleMetadata::default(),
                ),
                false => series
                    .sample_metadata
                    .extend_from_slice(&part.sample_metadata),
            }
        }

        series.samples.extend_from_slice(&part.samples);
    }

    series
}

impl SeriesSink for SeriesParts {
    const MATERIALIZES: bool = true;
    const SERIES_COST: usize = 0;

    fn push(&mut self, sample: (i64, f64), metadata: MetricSampleMetadata, bound: i64) -> usize {
        self.last().push(sample, metadata, bound)
    }

    fn push_run(
        &mut self,
        times: &[i64],
        values: &[f64],
        metadata: MetricSampleMetadata,
        bound: i64,
    ) -> usize {
        self.last().push_run(times, values, metadata, bound)
    }

    fn held(&self) -> usize {
        self.parts.iter().map(Series::held).sum()
    }

    /// The parts of `later` follow; nothing is copied.
    fn then(&mut self, mut later: Self) -> bool {
        self.parts.append(&mut later.parts);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(samples: &[(i64, f64)], metadata: Option<MetricSampleMetadata>) -> SeriesParts {
        let mut part = SeriesParts::default();

        for &sample in samples {
            part.push(sample, metadata.unwrap_or_default(), i64::MAX);
        }

        part
    }

    /// Joined parts finish as one series given the same samples in the same order.
    #[test]
    fn joined_parts_match_one_series() {
        let delta = MetricSampleMetadata::new(MetricTemporality::Delta, Some(true), Some(5));

        type Read<'a> = (&'a [(i64, f64)], Option<MetricSampleMetadata>);

        let reads: [Read; 3] = [
            (&[(30, 3.0), (20, 2.0), (10, 1.0)], None),
            (&[(60, 6.0), (50, 5.0), (40, 4.0)], Some(delta)),
            (&[(60, 7.0), (70, 8.0)], None),
        ];

        let mut parts = SeriesParts::default();
        let mut whole = Series::default();

        for (samples, metadata) in reads {
            assert!(parts.then(part(samples, metadata)));

            for &sample in samples {
                whole.push(sample, metadata.unwrap_or_default(), i64::MAX);
            }
        }

        assert_eq!(parts.held(), 8);
        whole.finish();

        let joined = parts.joined(LabelSet::new());
        assert_eq!(joined.samples, whole.samples);
        assert_eq!(joined.sample_metadata, whole.sample_metadata);
    }
}
