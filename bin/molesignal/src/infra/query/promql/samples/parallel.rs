// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Files whose samples follow each other in time, folded in parallel. A compacted hour holds one
//! hour and the next file starts after it, so each file is decoded and folded on its own, on the
//! query execution threads, and the folds are joined in time order. Reading them one after
//! another left all but one core idle, decoding and folding a day of a metric on one thread.

use domain::storage::QueryFile;

use super::*;
use crate::infra::query::executor;

/// Whether each file's samples all come after every sample of the file before it, by the
/// catalog's event times, so that the files can be folded on their own and joined in order.
pub(super) fn follow_each_other(files: &[QueryFile]) -> bool {
    files.len() > 1
        && files
            .windows(2)
            .all(|pair| pair[1].time_range.start.0 > pair[0].time_range.end.0)
}

impl FileRead {
    /// Folds each file on its own, several at once, and joins the folds in file order. Each fold
    /// holds one batch of its file at a time and hands back only what it keeps per series. False
    /// when a series can no longer be folded.
    pub(super) async fn folded_files<S: SeriesSink + Send + 'static>(
        &self,
        files: Vec<(String, u64, i64)>,
        matchers: Arc<Matchers>,
        filter: Arc<MetricFilter>,
        builder: &mut SeriesBuilder<'_, S>,
        lease: Option<&budget::Lease>,
    ) -> Result<bool> {
        let (start_us, end_us) = self.window;

        let folds = files.into_iter().map(|(object_key, size_bytes, _)| {
            let open = self.read(object_key, size_bytes);
            let (matchers, filter) = (matchers.clone(), filter.clone());

            let fold = async move {
                let mut stream = open.await?;
                let mut file =
                    SeriesBuilder::<S>::new(&matchers, &filter, start_us, end_us, usize::MAX);

                while let Some(batch) = stream.next().await {
                    file.push(&batch?)?;
                }

                Ok::<_, Error>(file.sealed())
            };

            let task = executor::spawn(fold);
            async move { joined(task.await)? }
        });

        // In file order, so that each fold joins after the files before it.
        let mut folds = stream::iter(folds).buffered(CONCURRENT_FILE_READS);

        while let Some(file) = folds.try_next().await? {
            let Some(file) = file else {
                return Ok(false);
            };

            let Some(added) = builder.absorb(file) else {
                return Ok(false);
            };

            if let Some(lease) = lease {
                lease.charge(added).await?;
            }
        }

        Ok(true)
    }
}
