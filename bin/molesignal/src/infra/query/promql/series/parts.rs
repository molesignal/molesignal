// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! A series' samples kept as the files gave them, one file at a time, and joined only once all are
//! read: joining each file as it came grew the series' samples a file at a time, copying them
//! each time it grew, on the one thread that gathers the files. Each file's samples are kept in
//! memory of their own, sized once when the file's series index says how many there are: grown
//! file by file instead, a day's samples of every series took twice their memory and were copied
//! about as often as they grew.

use super::*;

/// What one file gave a series, or what was read since the last file was closed.
#[derive(Default)]
struct File {
    series: Series,
    /// Whether the file is closed: it keeps the series' rows newest first, so its samples are runs
    /// to turn.
    sealed: bool,
}

/// The samples of one series, a [`File`] for each file that gave some, in the order read.
#[derive(Default)]
pub(in crate::infra::query::promql) struct SeriesParts {
    files: Vec<File>,
}

impl SeriesParts {
    /// The series' samples in `series`, whose samples go and whose memory is used again: the files
    /// joined in the order read, the newest-first runs of each closed file turned, and then
    /// finished as [`Series::finish`] does, sorted by time, a time read twice keeping the value
    /// read last.
    ///
    /// A file keeps a series' rows newest first, so a file's samples are copied in reverse, which
    /// turns them in the same pass; joined in order of time, they need no pass to find them sorted.
    pub(in crate::infra::query::promql) fn join_into(self, series: &mut Series) {
        series.samples.clear();
        series.sample_metadata.clear();

        let total = self.held();
        let metadata = self
            .files
            .iter()
            .any(|file| !file.series.sample_metadata.is_empty());

        series.samples.reserve(total);

        if metadata {
            series.sample_metadata.reserve(total);
        }

        let mut sorted = true;

        for File {
            series: file,
            sealed,
        } in self.files
        {
            let at = series.samples.len();

            // A file's metadata is empty, meaning the default for every sample, or one per sample.
            if metadata {
                match file.sample_metadata.is_empty() {
                    true => series
                        .sample_metadata
                        .resize(at + file.samples.len(), MetricSampleMetadata::default()),
                    false => series
                        .sample_metadata
                        .extend_from_slice(&file.sample_metadata),
                }
            }

            // A file whose samples are all newest first, with no metadata to turn alongside.
            let turned = sealed && !metadata && {
                series.samples.extend(file.samples.iter().rev());
                series.samples[at..].is_sorted_by(|a, b| a.0 < b.0)
            };

            if !turned {
                series.samples.truncate(at);
                series.samples.extend_from_slice(&file.samples);

                if sealed {
                    let metadata = series
                        .sample_metadata
                        .get_mut(at..series.samples.len())
                        .unwrap_or_default();

                    turn_newest_first_runs(&mut series.samples[at..], metadata);
                }
            }

            sorted &= turned
                && (at == 0
                    || file.samples.is_empty()
                    || series.samples[at - 1].0 < series.samples[at].0);
        }

        if !sorted {
            series.finish();
        }
    }

    /// The samples of the file being read, begun when it gives its first.
    fn open(&mut self) -> &mut Series {
        if self.files.last().is_none_or(|file| file.sealed) {
            self.files.push(File::default());
        }

        let last = self.files.len() - 1;
        &mut self.files[last].series
    }
}

impl SeriesSink for SeriesParts {
    const MATERIALIZES: bool = true;
    const SERIES_COST: usize = 0;

    fn push(&mut self, sample: (i64, f64), metadata: MetricSampleMetadata, bound: i64) -> usize {
        self.open().push(sample, metadata, bound)
    }

    fn push_run(
        &mut self,
        times: &[i64],
        values: &[f64],
        metadata: MetricSampleMetadata,
        bound: i64,
    ) -> usize {
        self.open().push_run(times, values, metadata, bound)
    }

    fn reserve(&mut self, samples: usize) {
        if samples > 0 {
            self.open().samples.reserve_exact(samples);
        }
    }

    fn held(&self) -> usize {
        self.files.iter().map(|file| file.series.held()).sum()
    }

    /// Closes the file being read; its newest-first runs are turned as the files join.
    fn seal(&mut self, _bound: i64) -> Option<usize> {
        if let Some(file) = self.files.last_mut()
            && !file.sealed
        {
            match file.series.samples.is_empty() {
                true => _ = self.files.pop(),
                false => file.sealed = true,
            }
        }

        Some(0)
    }

    /// The files of `later` follow; nothing is copied.
    fn then(&mut self, mut later: Self) -> bool {
        self.files.append(&mut later.files);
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

    /// Joined parts, each file's runs turned as they join, finish as one series given the same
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

    /// Each file a task reads is kept apart, closed as it is sealed, and the files join as one
    /// series given the same samples.
    #[test]
    fn the_files_of_a_task_are_kept_apart() {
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

        let kept = task
            .files
            .iter()
            .map(|file| (file.series.samples.len(), file.sealed))
            .collect::<Vec<_>>();
        assert_eq!(kept, [(3, true), (3, true), (3, true)]);

        whole.finish();

        let mut joined = Series::default();
        task.join_into(&mut joined);
        assert_eq!(joined.samples, whole.samples);
    }

    /// A file made room for holds its samples in memory of exactly their size; a sealed file with
    /// nothing new, or a file given no sample, leaves nothing behind.
    #[test]
    fn a_file_made_room_for_takes_no_more() {
        let mut parts = SeriesParts::default();

        parts.reserve(3);
        parts.push_run(
            &[30, 20, 10],
            &[3.0, 2.0, 1.0],
            MetricSampleMetadata::default(),
            i64::MAX,
        );
        parts.seal(i64::MAX);
        parts.seal(i64::MAX);
        parts.reserve(5);
        parts.seal(i64::MAX);

        assert_eq!(parts.files.len(), 1);
        assert_eq!(parts.files[0].series.samples.capacity(), 3);

        let mut joined = Series::default();
        parts.join_into(&mut joined);
        assert_eq!(joined.samples, [(10, 1.0), (20, 2.0), (30, 3.0)]);
    }

    /// Files newest first, in time order or out of it, overlapping, repeating a time, sealed with
    /// nothing new or left unsealed at the end and split among tasks join as they did when each
    /// file was turned as it was sealed.
    #[test]
    fn any_files_join_as_turned_files_did() {
        let mut seed = 7u64;

        let mut next = |below: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % below
        };

        for _ in 0..500 {
            let mut parts = SeriesParts::default();
            let mut task = SeriesParts::default();
            let mut base = 0;

            for _ in 0..next(6) {
                let len = next(5) as i64;
                let mut file: Vec<(i64, f64)> = (0..len)
                    .map(|at| (base + at * 10, next(100) as f64))
                    .collect();

                let last = file.len().saturating_sub(1);

                match next(4) {
                    0 => {}
                    1 if len > 1 => file.swap(0, last),
                    1 => {}
                    _ => file.reverse(),
                }

                if next(5) == 0 && len > 1 {
                    file[1].0 = file[0].0;
                }

                base += match next(3) {
                    0 => -15,
                    _ => len * 10 + 5,
                };

                for &sample in &file {
                    task.push(sample, MetricSampleMetadata::default(), i64::MAX);
                }

                if next(6) != 0 {
                    task.seal(i64::MAX);
                }

                if next(3) == 0 {
                    task.seal(i64::MAX);
                    assert!(parts.then(std::mem::take(&mut task)));
                }
            }

            assert!(parts.then(task));

            // As the parts joined when each file was turned as it was sealed.
            let mut reference = Series::default();

            for file in &parts.files {
                let mut samples = file.series.samples.clone();

                if file.sealed {
                    turn_newest_first_runs(&mut samples, &mut []);
                }

                reference.samples.extend(samples);
            }

            reference.finish();

            let mut joined = Series::default();
            parts.join_into(&mut joined);
            assert_eq!(joined.samples, reference.samples);
        }
    }
}
