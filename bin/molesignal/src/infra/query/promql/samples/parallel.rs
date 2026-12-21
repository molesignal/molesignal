// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Files, or pieces of them, read and folded several at a time on the query execution threads, and
//! joined in file order. A scan that keeps its samples reads every file so. One that folds them
//! can as long as the files follow each other in time: a compacted hour holds one hour and the
//! next file starts after it.

use domain::storage::QueryFile;

use super::{indexed::Piece, *};
use crate::infra::query::executor;

/// How many files, from the first, hold only samples that come before every sample of the files
/// after them, by the catalog's event times. The files are in order of their first times.
pub(super) fn following_each_other(files: &[QueryFile]) -> usize {
    files
        .iter()
        .zip(files.iter().skip(1).map(Some).chain([None]))
        .take_while(|(file, next)| {
            next.is_none_or(|next| next.time_range.start.0 > file.time_range.end.0)
        })
        .count()
}

/// What one task reads: some series of a file with a series index, or a file by its label columns.
enum Part {
    Series(SampleFile, Piece),
    Rows(SampleFile),
}

/// What a task read: its rows, and its series unless one could not be folded.
struct Folded<S> {
    rows: u64,
    series: Option<Vec<Keyed<S>>>,
}

impl FileRead {
    /// Reads the files a few parts at a time and joins what each gives in file order; `count` is
    /// told the rows of each part. Each part holds one batch at a time and what it keeps of each
    /// series. False when a series can no longer be folded.
    pub(super) async fn joined_files<S: SeriesSink + Send + 'static>(
        &self,
        files: Vec<SampleFile>,
        selector: &Selector,
        builder: &mut SeriesBuilder<'_, S>,
        lease: Option<&budget::Lease>,
        mut count: impl FnMut(u64) -> Result<()>,
    ) -> Result<bool> {
        let parts = self.parts(files, selector).await;

        // Each read runs as its own task, so it finishes and hands its storage permit back
        // while this query waits for its sample budget: a read held paused inside the stream
        // kept its permit, and eight such reads held every permit of the store.
        let reads = parts.into_iter().map(|part| {
            let (read, selector) = (self.clone(), selector.clone());
            let task = executor::spawn(async move { read.fold_part(part, &selector).await });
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

    /// The files in order, each as the pieces its series index gives for the selector, or whole.
    async fn parts(&self, files: Vec<SampleFile>, selector: &Selector) -> Vec<Part> {
        let mut parts = Vec::with_capacity(files.len());

        let mut indexed = stream::iter(files.into_iter().map(|file| async move {
            let index = match &file.series_key {
                Some(key) => self.series.get(self.store.as_ref(), key).await,
                None => None,
            };

            (file, index)
        }))
        .buffered(CONCURRENT_FILE_READS);

        while let Some((file, index)) = indexed.next().await {
            let pieces = index.and_then(|index| {
                indexed::pieces(
                    &index,
                    &selector.filter,
                    &selector.matchers,
                    self.projection.as_deref(),
                )
            });

            match pieces {
                Some(pieces) => parts.extend(
                    pieces
                        .into_iter()
                        .map(|piece| Part::Series(file.clone(), piece)),
                ),
                None => parts.push(Part::Rows(file)),
            }
        }

        parts
    }

    async fn fold_part<S: SeriesSink>(self, part: Part, selector: &Selector) -> Result<Folded<S>> {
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
            Part::Rows(file) => {
                let mut batches = self.read(file).await?;
                let mut rows = 0;

                while let Some(batch) = batches.next().await {
                    let batch = batch?;
                    rows += batch.num_rows() as u64;
                    builder.push(&batch)?;
                }

                rows
            }
        };

        Ok(Folded {
            rows,
            series: builder.sealed(),
        })
    }
}
