// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! A series' samples kept as the files gave them, one file at a time, and joined only once all are
//! read: joining each file as it came grew the series' samples a file at a time, copying them
//! each time it grew, on the one thread that gathers the files. Each file's samples are kept in
//! memory of their own, sized once when the file's series index says how many there are: grown
//! file by file instead, a day's samples of every series took twice their memory and were copied
//! about as often as they grew.
//!
//! A file whose series index holds the times of its rows gives each series its values alone: the
//! times stay in the index, which the files' series mostly share, and are read again as the files
//! join. Kept beside each value, they were half of what a day's range query wrote to memory.

use std::ops::Range;

use super::*;
use crate::infra::storage::series_index::SeriesIndex;

/// What one file gave a series, or what was read since the last file was closed.
#[derive(Default)]
struct File {
    series: Series,
    /// The samples of the file whose times are in its series index, in place of `series`.
    indexed: Option<Indexed>,
    /// How many samples the file is said to give, made room for when the first comes.
    expected: usize,
    /// Whether the file is closed: it keeps the series' rows newest first, so its samples are runs
    /// to turn.
    sealed: bool,
}

/// Samples of a series in the order a file gave them, their times a run of those the file's series
/// index holds for the series.
struct Indexed {
    index: Arc<SeriesIndex>,
    series: usize,
    /// The places of the samples' times among the series' times in the index.
    times: Range<usize>,
    values: Vec<f64>,
}

impl Indexed {
    fn times(&self) -> &[i64] {
        &self.index.times(self.series).unwrap_or_default()[self.times.clone()]
    }
}

/// Where a run of a joined series' times comes from: a run of those a series index holds for a
/// series, which other series of the file mostly share.
#[derive(Clone)]
pub(in crate::infra::query::promql) struct TimesOf {
    index: Arc<SeriesIndex>,
    /// The address of the series' times in the index: the same for the series that share them.
    list: usize,
    times: Range<usize>,
}

impl PartialEq for TimesOf {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.index, &other.index)
            && self.list == other.list
            && self.times == other.times
    }
}

/// A series joined from its parts ([`SeriesParts::join_into`]), in memory that the next series
/// joined uses again.
#[derive(Default)]
pub(in crate::infra::query::promql) struct Joined {
    pub(in crate::infra::query::promql) series: Series,
    resets: Vec<usize>,
    plain: bool,
    times: Vec<TimesOf>,
    indexed: bool,
}

impl Joined {
    /// The place of every sample followed by a smaller one, when the samples are a plain counter's
    /// as [`CounterSteps`] takes them: in strictly increasing time, all finite and with no
    /// metadata.
    pub(in crate::infra::query::promql) fn resets(&self) -> Option<&[usize]> {
        self.plain.then_some(self.resets.as_slice())
    }

    /// Where the times of a plain counter's samples come from, when every file's are in its series
    /// index: two series joined with the same have their samples at the same times.
    pub(in crate::infra::query::promql) fn times(&self) -> Option<&[TimesOf]> {
        (self.plain && self.indexed).then_some(self.times.as_slice())
    }
}

impl File {
    fn len(&self) -> usize {
        self.series.samples.len() + self.indexed.as_ref().map_or(0, |part| part.values.len())
    }

    /// The file's samples as a [`Series`], to take samples that do not go with its indexed ones.
    fn samples(&mut self) -> &mut Series {
        if let Some(part) = self.indexed.take() {
            self.series.samples = part
                .times()
                .iter()
                .copied()
                .zip(part.values.iter().copied())
                .collect();
        }

        self.series
            .samples
            .reserve_exact(std::mem::take(&mut self.expected));

        &mut self.series
    }

    /// The samples of `series` of `index` at the times `times` of the index: added to the file's
    /// indexed samples when they follow them. False when the file holds samples of another kind.
    fn push_indexed(
        &mut self,
        index: &Arc<SeriesIndex>,
        series: usize,
        times: &Range<usize>,
        values: &[f64],
    ) -> bool {
        match &mut self.indexed {
            Some(part)
                if Arc::ptr_eq(&part.index, index)
                    && part.series == series
                    && part.times.end == times.start =>
            {
                part.values.extend_from_slice(values);
                part.times.end = times.end;
                true
            }
            None if self.series.samples.is_empty() => {
                let mut kept =
                    Vec::with_capacity(std::mem::take(&mut self.expected).max(values.len()));
                kept.extend_from_slice(values);

                self.indexed = Some(Indexed {
                    index: index.clone(),
                    series,
                    times: times.clone(),
                    values: kept,
                });

                true
            }
            _ => false,
        }
    }

    /// Adds the file's samples to `into` in the order given, or in the reverse order when `reverse`.
    fn copy_into(&self, into: &mut Vec<(i64, f64)>, reverse: bool) {
        match (&self.indexed, reverse) {
            (Some(part), false) => into.extend(
                part.times()
                    .iter()
                    .copied()
                    .zip(part.values.iter().copied()),
            ),
            (Some(part), true) => into.extend(
                part.times()
                    .iter()
                    .rev()
                    .copied()
                    .zip(part.values.iter().rev().copied()),
            ),
            (None, false) => into.extend_from_slice(&self.series.samples),
            (None, true) => into.extend(self.series.samples.iter().rev()),
        }
    }
}

/// The samples of one series, a [`File`] for each file that gave some, in the order read.
#[derive(Default)]
pub(in crate::infra::query::promql) struct SeriesParts {
    files: Vec<File>,
}

impl SeriesParts {
    /// The series' samples in `joined`: the files joined in the order read, the newest-first runs
    /// of each closed file turned, and then finished as [`Series::finish`] does, sorted by time, a
    /// time read twice keeping the value read last.
    ///
    /// A file keeps a series' rows newest first, so a file's samples are copied in reverse, which
    /// turns them in the same pass; joined in order of time, they need no pass to find them sorted.
    /// A plain counter's resets ([`Joined::resets`]) are found as each file is copied, while it is
    /// still in cache.
    pub(in crate::infra::query::promql) fn join_into(self, joined: &mut Joined) {
        let Joined {
            series,
            resets,
            plain,
            times,
            indexed,
        } = joined;

        series.samples.clear();
        series.sample_metadata.clear();
        resets.clear();
        times.clear();

        let total = self.held();
        let metadata = self
            .files
            .iter()
            .any(|file| !file.series.sample_metadata.is_empty());

        series.samples.reserve(total);

        if metadata {
            series.sample_metadata.reserve(total);
        }

        (*plain, *indexed) = (!metadata, true);

        for file in self.files {
            let at = series.samples.len();
            let len = file.len();

            match &file.indexed {
                Some(part) => times.push(TimesOf {
                    index: part.index.clone(),
                    list: part.index.times(part.series).unwrap_or_default().as_ptr() as usize,
                    times: part.times.clone(),
                }),
                None => *indexed = false,
            }

            // A file's metadata is empty, meaning the default for every sample, or one per sample.
            if metadata {
                match file.series.sample_metadata.is_empty() {
                    true => series
                        .sample_metadata
                        .resize(at + len, MetricSampleMetadata::default()),
                    false => series
                        .sample_metadata
                        .extend_from_slice(&file.series.sample_metadata),
                }
            }

            // A file whose samples are all newest first, with no metadata to turn alongside; the
            // check also looks at the last sample before the file.
            let turned = file.sealed && !metadata && {
                file.copy_into(&mut series.samples, true);
                let from = at.saturating_sub(1);
                resets_after(&series.samples[from..], from, resets)
            };

            if !turned {
                *plain = false;
                series.samples.truncate(at);
                file.copy_into(&mut series.samples, false);

                if file.sealed {
                    let metadata = series
                        .sample_metadata
                        .get_mut(at..series.samples.len())
                        .unwrap_or_default();

                    turn_newest_first_runs(&mut series.samples[at..], metadata);
                }
            }
        }

        if !*plain {
            resets.clear();
            series.finish();
        }
    }

    /// The file being read, begun when it gives its first sample.
    fn open(&mut self) -> &mut File {
        if self.files.last().is_none_or(|file| file.sealed) {
            self.files.push(File::default());
        }

        let last = self.files.len() - 1;
        &mut self.files[last]
    }
}

impl SeriesSink for SeriesParts {
    const MATERIALIZES: bool = true;
    const SERIES_COST: usize = 0;

    fn push(&mut self, sample: (i64, f64), metadata: MetricSampleMetadata, bound: i64) -> usize {
        self.open().samples().push(sample, metadata, bound)
    }

    fn push_run(
        &mut self,
        times: &[i64],
        values: &[f64],
        metadata: MetricSampleMetadata,
        bound: i64,
    ) -> usize {
        self.open()
            .samples()
            .push_run(times, values, metadata, bound)
    }

    fn push_indexed(
        &mut self,
        index: &Arc<SeriesIndex>,
        series: usize,
        times: Range<usize>,
        values: &[f64],
        metadata: MetricSampleMetadata,
        bound: i64,
    ) -> usize {
        let file = self.open();

        if metadata == MetricSampleMetadata::default()
            && file.push_indexed(index, series, &times, values)
        {
            return values.len();
        }

        let times = &index.times(series).unwrap_or_default()[times];
        file.samples().push_run(times, values, metadata, bound)
    }

    fn reserve(&mut self, samples: usize) {
        if samples > 0 {
            self.open().expected = samples;
        }
    }

    fn held(&self) -> usize {
        self.files.iter().map(File::len).sum()
    }

    /// Closes the file being read; its newest-first runs are turned as the files join.
    fn seal(&mut self, _bound: i64) -> Option<usize> {
        if let Some(file) = self.files.last_mut()
            && !file.sealed
        {
            match file.len() == 0 {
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
    use arrow::{
        array::{ArrayRef, Float64Array, TimestampMicrosecondArray},
        datatypes::{Field, Schema as ArrowSchema},
    };
    use domain::storage::{DatasetTypeId, type_id::builtin};

    use super::*;
    use crate::infra::storage::series_index::SeriesIndexBuilder;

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

        let joined = joined(parts);
        assert!(joined.resets().is_none());
        assert_eq!(joined.series.samples, whole.samples);
        assert_eq!(joined.series.sample_metadata, whole.sample_metadata);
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

        let joined = joined(task);
        assert!(joined.resets().is_none());
        assert_eq!(joined.series.samples, whole.samples);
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

        let joined = joined(parts);
        assert_eq!(joined.resets(), Some(&[][..]));
        assert_eq!(joined.series.samples, [(10, 1.0), (20, 2.0), (30, 3.0)]);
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

            let joined = joined(parts);
            assert_eq!(joined.series.samples, reference.samples);

            // A plain counter's resets are those a pass over the joined samples finds.
            let found = CounterSteps::of(&joined.series).map(|_| resets_of(&reference.samples));
            assert!(joined.resets().is_none() || joined.resets() == found.as_deref());
            // No file has a series index: only a series of no file has its times from them all.
            assert!(joined.times().is_none_or(<[_]>::is_empty));
        }
    }

    /// The series index of a file of eight series sampled at `times`, newest first: an index keeps
    /// times only that series share.
    fn index_of(times: &[i64]) -> Arc<SeriesIndex> {
        let rows = (0..8)
            .flat_map(|host| times.iter().map(move |time| (host, *time)))
            .collect::<Vec<_>>();

        let column = TimestampMicrosecondArray::from_iter_values(rows.iter().map(|row| row.1));
        let names = StringArray::from_iter_values(rows.iter().map(|_| "up"));
        let hosts = StringArray::from_iter_values(rows.iter().map(|row| format!("h{}", row.0)));
        let values = Float64Array::from(vec![1.0; column.len()]);

        let schema = ArrowSchema::new(vec![
            Field::new("_timestamp", column.data_type().clone(), false),
            Field::new(METRIC_NAME_FIELD, DataType::Utf8, false),
            Field::new("host", DataType::Utf8, false),
            Field::new("value", DataType::Float64, true),
        ]);

        let columns: Vec<ArrayRef> = vec![
            Arc::new(column),
            Arc::new(names),
            Arc::new(hosts),
            Arc::new(values),
        ];

        let batch = RecordBatch::try_new(Arc::new(schema), columns).unwrap();
        let samples = DatasetTypeId::builtin(builtin::DATASET_METRIC_SAMPLES);
        let mut builder = SeriesIndexBuilder::new(&samples).unwrap();

        builder.add(&batch);

        let index = builder.finish().unwrap();
        assert!(index.has_times());
        Arc::new(index)
    }

    /// The places of the samples followed by a smaller one.
    fn resets_of(samples: &[(i64, f64)]) -> Vec<usize> {
        let mut resets = Vec::new();
        assert!(resets_after(samples, 0, &mut resets));
        resets
    }

    /// Samples whose times are in a series index are kept as their values alone, runs of one file
    /// that follow each other as one, and join as the same samples given with their times; a run
    /// that does not follow, or a sample given without the index, turns the file's values into
    /// samples.
    #[test]
    fn indexed_samples_join_as_samples_with_times() {
        let older = index_of(&[40, 30, 20, 10]);
        let newer = index_of(&[90, 80, 70, 60, 50]);
        let default = MetricSampleMetadata::default();

        // A run of a file's times, its values and whether the file closes after it.
        type Run<'a> = (&'a Arc<SeriesIndex>, Range<usize>, &'a [f64], bool);

        // The newer file's second run does not follow its first: it skips the time 70.
        let runs: [Run; 4] = [
            (&older, 0..2, &[4.0, 3.0], false),
            (&older, 2..4, &[5.0, 1.0], true),
            (&newer, 0..2, &[9.0, 8.0], false),
            (&newer, 3..5, &[6.0, 5.5], true),
        ];

        let mut indexed = SeriesParts::default();
        let mut given = SeriesParts::default();

        for (index, times, values, sealed) in runs {
            let at = &index.times(0).unwrap()[times.clone()];

            indexed.reserve(times.len());
            indexed.push_indexed(index, 0, times, values, default, 0);
            given.push_run(at, values, default, 0);

            if sealed {
                indexed.seal(0);
                given.seal(0);
            }
        }

        let kept = indexed
            .files
            .iter()
            .map(|file| {
                (
                    file.indexed.as_ref().map(|part| part.times.clone()),
                    file.len(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(kept, [(Some(0..4), 4), (None, 4)]);
        assert_eq!(indexed.held(), 8);

        let (joined, expected) = (joined(indexed), joined(given));
        assert_eq!(joined.series.samples, expected.series.samples);
        assert_eq!(
            joined.resets(),
            Some(&resets_of(&joined.series.samples)[..])
        );
        assert_eq!(joined.resets(), Some(&[1][..]));
        assert!(joined.times().is_none());
    }

    /// Series joined from the same runs of their files' series indexes come at the same times,
    /// whatever their values; another run, or a file without the index, does not.
    #[test]
    fn series_of_the_same_index_runs_share_their_times() {
        let older = index_of(&[40, 30, 20, 10]);
        let newer = index_of(&[90, 80, 70, 60, 50]);
        let default = MetricSampleMetadata::default();

        let parts = |series: usize, runs: &[(&Arc<SeriesIndex>, Range<usize>)], scale: f64| {
            let mut parts = SeriesParts::default();

            for (index, times) in runs {
                let values = times
                    .clone()
                    .map(|at| 100.0 - at as f64 * scale)
                    .collect::<Vec<_>>();
                parts.push_indexed(index, series, times.clone(), &values, default, 0);
                parts.seal(0);
            }

            joined(parts)
        };

        let runs = [(&older, 0..4), (&newer, 1..5)];
        let (one, other) = (parts(0, &runs, 1.0), parts(5, &runs, 2.5));
        let shorter = parts(0, &[(&older, 0..4), (&newer, 2..5)], 1.0);

        assert!(one.times().is_some());
        assert_eq!(one.series.samples.len(), 8);
        assert!(one.times() == other.times());
        assert!(one.times() != shorter.times());

        let mut given = SeriesParts::default();
        given.push_run(&[40, 30, 20, 10], &[4.0, 3.0, 2.0, 1.0], default, 0);
        given.seal(0);
        assert!(joined(given).times().is_none());
    }

    /// The series `parts` join as.
    fn joined(parts: SeriesParts) -> Joined {
        let mut joined = Joined::default();
        parts.join_into(&mut joined);
        joined
    }
}
