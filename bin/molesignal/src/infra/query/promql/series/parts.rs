// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! A series' samples kept as the files gave them, one part a file, and joined only once all are
//! read: joining each file as it came grew the series' samples a file at a time, copying them
//! each time it grew, on the one thread that gathers the files.

use super::*;

/// The samples of one series, a [`Series`] for each task that read some: the files a task reads
/// one after another go into one part.
#[derive(Default)]
pub(in crate::infra::query::promql) struct SeriesParts {
    parts: Vec<Series>,
    /// The samples of the last part whose newest-first runs have been turned: those of the files
    /// sealed so far.
    turned: usize,
}

impl SeriesParts {
    /// The series' samples in `series`, whose samples go and whose memory is used again: the parts
    /// joined in the order read and then finished as [`Series::finish`] does, sorted by time, a
    /// time read twice keeping the value read last.
    pub(in crate::infra::query::promql) fn join_into(self, series: &mut Series) {
        series.samples.clear();
        series.sample_metadata.clear();

        let total = self.parts.iter().map(|part| part.samples.len()).sum();
        let metadata = self
            .parts
            .iter()
            .any(|part| !part.sample_metadata.is_empty());

        series.samples.reserve(total);

        if metadata {
            series.sample_metadata.reserve(total);
        }

        for part in self.parts {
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

        series.finish();
    }

    fn last(&mut self) -> &mut Series {
        if self.parts.is_empty() {
            self.parts.push(Series::default());
        }

        let last = self.parts.len() - 1;
        &mut self.parts[last]
    }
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

    /// Turns the newest-first runs of what the file gave, on the thread that read it, so that the
    /// joined parts of files read in order of time are in order already.
    fn seal(&mut self, _bound: i64) -> Option<usize> {
        if let Some(part) = self.parts.last_mut() {
            // Metadata is none, or one for every sample.
            let metadata = part
                .sample_metadata
                .get_mut(self.turned..)
                .unwrap_or_default();

            turn_newest_first_runs(&mut part.samples[self.turned..], metadata);
            self.turned = part.samples.len();
        }

        Some(0)
    }

    /// The parts of `later` follow; nothing is copied.
    fn then(&mut self, mut later: Self) -> bool {
        if !later.parts.is_empty() {
            self.turned = later.turned;
        }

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

        part.seal(i64::MAX);
        part
    }

    /// Joined parts, each turned as its file was sealed, finish as one series given the same
    /// samples in the same order.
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

        let mut joined = Series::default();
        parts.join_into(&mut joined);
        assert_eq!(joined.samples, whole.samples);
        assert_eq!(joined.sample_metadata, whole.sample_metadata);
    }

    /// The files one task reads go into one part, each file's runs turned as it is sealed, and
    /// join as one series given the same samples.
    #[test]
    fn the_files_of_a_task_are_one_part() {
        let files: [&[(i64, f64)]; 3] = [
            &[(30, 3.0), (20, 2.0), (10, 1.0)],
            &[(60, 6.0), (50, 5.0), (40, 4.0)],
            &[(45, 9.0), (40, 7.0), (35, 8.0)],
        ];

        let mut task = SeriesParts::default();
        let mut whole = Series::default();

        for file in files {
            for &sample in file {
                task.push(sample, MetricSampleMetadata::default(), i64::MAX);
                whole.push(sample, MetricSampleMetadata::default(), i64::MAX);
            }

            task.seal(i64::MAX);
        }

        assert_eq!(task.parts.len(), 1);
        assert_eq!(
            task.parts[0].samples[..6],
            [10, 20, 30, 40, 50, 60].map(|t| (t, t as f64 / 10.0))
        );

        whole.finish();

        let mut joined = Series::default();
        task.join_into(&mut joined);
        assert_eq!(joined.samples, whole.samples);
    }
}
