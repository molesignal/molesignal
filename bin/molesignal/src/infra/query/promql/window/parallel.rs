// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! A range query's selector read and evaluated a few series at a time on the query execution
//! threads. Each task joins the parts its series were read in, finishes them and evaluates their
//! windows; the tasks' results come back in the order of the series. Done on the thread that
//! gathered the files, this was most of a day's range query, with the other threads idle.

use futures::stream::{self, Stream, StreamExt};

use super::*;
use crate::infra::query::{executor, promql::samples::joined};

/// Samples one task evaluates at least: fewer, and handing a task over costs more than its work.
const MIN_CHUNK_SAMPLES: usize = 64 * 1024;

/// Tasks per thread, so that a thread whose series take longer does not hold up the others.
const CHUNKS_PER_THREAD: usize = 4;

impl PromQLEngine {
    /// Reads a selector for every step of a range query, as
    /// [`load_matrix_for_query_range`](Self::load_matrix_for_query_range) does, keeping each
    /// series' samples in the parts the files gave them.
    pub(in crate::infra::query::promql) async fn load_parts_for_query_range(
        &self,
        vs: &VectorSelector,
        matrix_range: Duration,
        req: &QueryRequest,
    ) -> Result<Vec<(LabelSet, SeriesParts)>> {
        let span_us = req
            .time_range
            .end
            .0
            .saturating_sub(req.time_range.start.0)
            .max(1);

        let total_us = span_us.saturating_add(range_micros(matrix_range)).max(1);
        let range = Duration::from_micros(total_us as u64);

        let scanned = self
            .scan::<SeriesParts>(vs, range, req.time_range.end.0, req, None)
            .await?;

        scanned
            .ok_or_else(|| Error::internal("a selector read that keeps its samples was given up"))
    }

    /// `evaluate` applied to the labels and the samples of every series, joined and finished, a
    /// chunk of series at a time on the query threads; each chunk's results come in the order of
    /// its series, and the chunks in order. `evaluate` is also given the places of a series'
    /// resets when its samples are a plain counter's ([`SeriesParts::join_into`]).
    pub(in crate::infra::query::promql) fn evaluate_series<T, F>(
        &self,
        series: Vec<(LabelSet, SeriesParts)>,
        evaluate: F,
    ) -> impl Stream<Item = Result<Vec<T>>> + Send + 'static
    where
        T: Send + 'static,
        F: Fn(LabelSet, &Series, Option<&[usize]>) -> T + Send + Sync + 'static,
    {
        let evaluate = Arc::new(evaluate);

        let tasks = chunks(series, self.width).into_iter().map(move |chunk| {
            let evaluate = evaluate.clone();

            // One series' samples at a time, in memory that each series of the chunk uses again.
            let task = executor::spawn(async move {
                let (mut series, mut resets) = (Series::default(), Vec::new());

                chunk
                    .into_iter()
                    .map(|(labels, parts)| {
                        let plain = parts.join_into(&mut series, &mut resets);
                        evaluate(labels, &series, plain.then_some(resets.as_slice()))
                    })
                    .collect::<Vec<_>>()
            });

            async move { joined(task.await) }
        });

        stream::iter(tasks).buffered(self.width.max(1))
    }
}

/// The series cut, in order, into chunks of about the same samples: [`CHUNKS_PER_THREAD`] for
/// each of `width` threads, of [`MIN_CHUNK_SAMPLES`] samples at least.
fn chunks(series: Vec<(LabelSet, SeriesParts)>, width: usize) -> Vec<Vec<(LabelSet, SeriesParts)>> {
    let total: usize = series.iter().map(|(_, parts)| parts.held()).sum();
    let most = (total / (width.max(1) * CHUNKS_PER_THREAD)).max(MIN_CHUNK_SAMPLES);

    let mut chunks = Vec::new();
    let mut chunk = Vec::new();
    let mut samples = 0;

    for one in series {
        samples += one.1.held();
        chunk.push(one);

        if samples >= most {
            chunks.push(std::mem::take(&mut chunk));
            samples = 0;
        }
    }

    if !chunk.is_empty() {
        chunks.push(chunk);
    }

    chunks
}

/// A window function evaluated over every series at every step, as one range vector.
pub(in crate::infra::query::promql) async fn window_range(
    engine: &PromQLEngine,
    window: Window,
    series: Vec<(LabelSet, SeriesParts)>,
    range_us: i64,
    steps: Steps,
) -> Result<RangeVector> {
    let mut chunks = std::pin::pin!(engine.evaluate_series(
        series,
        move |labels, series, resets| {
            let labels = Arc::new(labels);
            let mut points = Vec::with_capacity(steps.count());

            window.each_step_of(series, resets, steps, range_us, |ts_us, value| {
                points.push(RangePoint {
                    ts_us,
                    labels: labels.clone(),
                    value,
                });
            });

            points
        }
    ));

    let mut points = Vec::new();

    while let Some(chunk) = chunks.next().await {
        points.extend(chunk?.into_iter().flatten());
    }

    Ok(RangeVector { points })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn series(samples: usize) -> (LabelSet, SeriesParts) {
        let mut parts = SeriesParts::default();

        for ts in 0..samples as i64 {
            parts.push((ts, 1.0), MetricSampleMetadata::default(), i64::MAX);
        }

        (LabelSet::new(), parts)
    }

    /// Chunks keep the series in order and hold [`MIN_CHUNK_SAMPLES`] samples at least.
    #[test]
    fn chunks_keep_order_and_size() {
        let all = (0..10).map(|_| series(MIN_CHUNK_SAMPLES / 4)).collect();
        let cut = chunks(all, 8);

        assert_eq!(cut.iter().map(Vec::len).collect::<Vec<_>>(), vec![4, 4, 2]);
        assert!(chunks(Vec::new(), 8).is_empty());
    }
}
