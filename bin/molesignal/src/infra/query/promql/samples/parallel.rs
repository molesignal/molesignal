// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Files, or pieces of them, read and folded several at a time on the query execution threads, and
//! joined in file order. A scan that keeps its samples reads every file so. One that folds them
//! joins runs of files that follow each other in time: a compacted hour is a run of one file, and
//! the files of an hour not yet compacted, whose times overlap, are one run read by one task.

use std::ops::Range;

use domain::storage::QueryFile;

use super::{indexed::Piece, *};
use crate::infra::query::executor;

/// The files in runs, by the catalog's event times: each sample of a run comes before every sample
/// of the runs after it, and a file overlaps another of its run. The files are in order of their
/// first times.
pub(super) fn runs(files: &[QueryFile]) -> Vec<Range<usize>> {
    let mut runs: Vec<Range<usize>> = Vec::new();
    let mut end = i64::MIN;

    for (at, file) in files.iter().enumerate() {
        match runs.last_mut() {
            Some(run) if file.time_range.start.0 <= end => run.end = at + 1,
            _ => runs.push(at..at + 1),
        }

        end = end.max(file.time_range.end.0);
    }

    runs
}

/// How many of the files, from the first, come before `after`, the first time of the samples read
/// after them: the runs that end before it.
pub(super) fn before(files: &[QueryFile], runs: &[Range<usize>], after: i64) -> usize {
    runs.iter()
        .take_while(|run| {
            files[run.start..run.end]
                .iter()
                .all(|file| file.time_range.end.0 < after)
        })
        .last()
        .map_or(0, |run| run.end)
}

/// `files` cut into the `runs` they fill, from the first; the runs past the last file are left
/// out.
pub(super) fn in_runs<T>(files: Vec<T>, runs: &[Range<usize>]) -> Vec<Vec<T>> {
    let mut files = files.into_iter();

    runs.iter()
        .map(|run| files.by_ref().take(run.len()).collect::<Vec<_>>())
        .take_while(|run| !run.is_empty())
        .collect()
}

/// What one task reads: some series of a file with a series index, a file by its label columns,
/// or the files of a run whose times overlap, one after another.
enum Part {
    Series(SampleFile, Piece),
    Rows(SampleFile),
    Overlapping(Vec<SampleFile>),
}

/// What a task read: its rows, and its series unless one could not be folded.
struct Folded<S> {
    rows: u64,
    series: Option<Vec<Keyed<S>>>,
}

impl FileRead {
    /// Reads the runs of files a few parts at a time and joins what each gives in file order;
    /// `count` is told the rows of each part. Each part holds one batch at a time and what it
    /// keeps of each series. False when a series can no longer be folded.
    pub(super) async fn joined_files<S: SeriesSink + Send + 'static>(
        &self,
        runs: Vec<Vec<SampleFile>>,
        selector: &Selector,
        builder: &mut SeriesBuilder<'_, S>,
        lease: Option<&Arc<budget::Lease>>,
        mut count: impl FnMut(u64) -> Result<()>,
    ) -> Result<bool> {
        let parts = self.parts(runs, selector).await;

        // Each read runs as its own task, so it finishes and hands its storage permit back
        // while this query waits for its sample budget: a read held paused inside the stream
        // kept its permit, and eight such reads held every permit of the store.
        let reads = parts.into_iter().map(|part| {
            let (read, selector, lease) = (self.clone(), selector.clone(), lease.cloned());
            let task = executor::spawn(async move { read.fold_part(part, &selector, lease).await });
            async move { joined(task.await)? }
        });

        // 按文件的顺序收齐：同一 series 同一时刻的重复样本仍以后面的文件为准。
        let mut reads = stream::iter(reads).buffered(CONCURRENT_FILE_READS);

        while let Some(Folded { rows, series }) = reads.try_next().await? {
            count(rows)?;

            let Some(series) = series else {
                return Ok(false);
            };

            let Some(added) = builder.absorb(series)? else {
                return Ok(false);
            };

            if let Some(lease) = lease {
                lease.charge(added).await?;
            }
        }

        Ok(true)
    }

    /// The runs in order: a file on its own as the pieces its series index gives for the
    /// selector, or whole, and the files of a run that overlap as one part.
    async fn parts(&self, runs: Vec<Vec<SampleFile>>, selector: &Selector) -> Vec<Part> {
        let mut parts = Vec::with_capacity(runs.len());

        let mut indexed = stream::iter(runs.into_iter().map(|mut run| async move {
            if run.len() > 1 {
                return vec![Part::Overlapping(run)];
            }

            let Some(file) = run.pop() else {
                return Vec::new();
            };

            match self.pieces(&file, selector).await {
                Some(pieces) => pieces
                    .into_iter()
                    .map(|piece| Part::Series(file.clone(), piece))
                    .collect(),
                None => vec![Part::Rows(file)],
            }
        }))
        .buffered(CONCURRENT_FILE_READS);

        while let Some(run) = indexed.next().await {
            parts.extend(run);
        }

        parts
    }

    /// The pieces of `file` its series index gives for the selector, or `None` when it is read by
    /// its label columns.
    async fn pieces(&self, file: &SampleFile, selector: &Selector) -> Option<Vec<Piece>> {
        let index = self
            .series
            .get(self.store.as_ref(), file.series_key.as_ref()?)
            .await?;

        indexed::pieces(&index, selector, self.projection.as_deref(), self.window)
    }

    async fn fold_part<S: SeriesSink>(
        self,
        part: Part,
        selector: &Selector,
        lease: Option<Arc<budget::Lease>>,
    ) -> Result<Folded<S>> {
        let (start_us, end_us) = self.window;

        let mut builder = SeriesBuilder::<S>::new(
            &selector.matchers,
            &selector.filter,
            start_us,
            end_us,
            usize::MAX,
        );

        let rows = match part {
            Part::Series(file, piece) => {
                self.read_piece(&file.object_key, file.size_bytes, &piece, &mut builder)
                    .await?
            }
            Part::Rows(file) => self.read_rows(file, &mut builder).await?,
            Part::Overlapping(files) => {
                let read = self
                    .read_overlapping(files, selector, &mut builder, lease.as_deref())
                    .await?;

                let Some(rows) = read else {
                    return Ok(Folded {
                        rows: 0,
                        series: None,
                    });
                };

                rows
            }
        };

        Ok(Folded {
            rows,
            series: builder.sealed(),
        })
    }

    /// Reads a file by its label columns into `builder`; returns the rows read.
    async fn read_rows<S: SeriesSink>(
        &self,
        file: SampleFile,
        builder: &mut SeriesBuilder<'_, S>,
    ) -> Result<u64> {
        let mut batches = self.read(file).await?;
        let mut rows = 0;

        while let Some(batch) = batches.next().await {
            let batch = batch?;
            rows += batch.num_rows() as u64;
            builder.push(&batch)?;
        }

        Ok(rows)
    }

    /// Reads files whose times overlap one after another into `builder`, each by its series index
    /// when it has one, as [`streamed_files`](Self::streamed_files) reads them: each file knows the
    /// first time of the next, and what it gave after that time is held, and charged to the lease,
    /// until the next file has been read. Returns the rows read, or `None` when a series can no
    /// longer be folded.
    async fn read_overlapping<S: SeriesSink>(
        &self,
        files: Vec<SampleFile>,
        selector: &Selector,
        builder: &mut SeriesBuilder<'_, S>,
        lease: Option<&budget::Lease>,
    ) -> Result<Option<u64>> {
        let bounds = files
            .iter()
            .skip(1)
            .map(|file| file.first_us)
            .chain([i64::MAX])
            .collect::<Vec<_>>();

        let (mut rows, mut charged) = (0, 0);

        for (file, bound) in files.into_iter().zip(bounds) {
            builder.read_until(bound);

            rows += match self.pieces(&file, selector).await {
                Some(pieces) => {
                    let mut rows = 0;

                    for piece in &pieces {
                        rows += self
                            .read_piece(&file.object_key, file.size_bytes, piece, builder)
                            .await?;
                    }

                    rows
                }
                None => self.read_rows(file, builder).await?,
            };

            let held = builder.held();

            if let Some(lease) = lease {
                lease.charge(held.saturating_sub(charged)).await?;
            }

            charged = charged.max(held);

            let Some(released) = builder.seal(bound) else {
                return Ok(None);
            };

            if let Some(lease) = lease {
                lease.release(released);
            }

            charged = charged.saturating_sub(released);
        }

        // What is still held is folded once the run is sealed, before the part is joined.
        if let Some(lease) = lease {
            lease.release(charged);
        }

        Ok(Some(rows))
    }
}
