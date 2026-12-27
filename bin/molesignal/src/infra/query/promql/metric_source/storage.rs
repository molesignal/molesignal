// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! What the streams of a selector have stored of a window: their files and the rows not yet in one.

use domain::storage::{DatasetTypeId, logical_query_dataset_types};
use futures::{StreamExt, TryStreamExt, stream};

use super::*;
use crate::infra::storage::index_bundle::SectionRef;

/// Streams of one selector read at a time.
const CONCURRENT_STREAMS: usize = 4;

/// A metrics stream that holds a selector's metrics, and what it has stored of the window read.
pub(in crate::infra::query::promql) struct MetricSource {
    /// Parquet sample scan projection: timestamp, value, labels, `metric_name` and the
    /// temporality metadata the evaluator needs. `None` reads every column.
    pub(in crate::infra::query::promql) sample_columns: Option<Vec<String>>,
    pub(in crate::infra::query::promql) files: Vec<QueryFile>,
    /// Segment id → where its series index lies.
    pub(in crate::infra::query::promql) series_keys: HashMap<String, SectionRef>,
    pub(in crate::infra::query::promql) buffered_batches: Vec<RecordBatch>,
}

/// The files of a stream, the keys of their series indexes and the buffered rows.
type Stored = (
    Vec<QueryFile>,
    HashMap<String, SectionRef>,
    Vec<RecordBatch>,
);

impl PromQLEngine {
    /// The queryable streams that may hold the filter's metrics in `window`, by name, with what
    /// they stored of it: the hot and raw files together with the rollups the compactor replaced
    /// them by, as one logical dataset.
    pub(in crate::infra::query::promql) async fn metric_sources(
        &self,
        org_id: &Id,
        filter: &MetricFilter,
        window: TimeRange,
    ) -> Result<Vec<MetricSource>> {
        let streams = self.holding_streams(org_id, filter, window).await?;

        let sources = streams
            .into_iter()
            .map(|(stream, stream_id)| self.metric_source(org_id, stream, stream_id, window));

        stream::iter(sources)
            .buffered(CONCURRENT_STREAMS)
            .try_filter_map(|source| async move { Ok(source) })
            .try_collect()
            .await
    }

    /// `None` when the stream may not be queried or is gone.
    async fn metric_source(
        &self,
        org_id: &Id,
        stream: String,
        stream_id: Id,
        window: TimeRange,
    ) -> Result<Option<MetricSource>> {
        let dataset_types = logical_query_dataset_types(StreamType::METRICS)?;

        let (sample_columns, stored) = match &self.streams {
            Some(streams) => {
                if !self.stream_settings(&stream_id).await?.queryable {
                    return Ok(None);
                }

                let seen = self.metric_sources.as_ref().map(|sources| &sources.seen);

                let remembered = match seen {
                    Some(seen) => seen.get(&stream_id.0).await,
                    None => None,
                };

                let read = read_as_current(
                    remembered,
                    streams.get(org_id, &stream, StreamType::METRICS),
                    |definition| self.stored(org_id, definition, &dataset_types, window),
                )
                .await?;

                let Some((definition, stored)) = read else {
                    return Ok(None);
                };

                if let Some(seen) = seen {
                    seen.insert(stream_id.0, definition.clone()).await;
                }

                (Some(sample_columns(&definition)), stored)
            }
            None => (
                None,
                self.stored_files(org_id, &stream, &dataset_types, window)
                    .await?,
            ),
        };

        let (mut files, series_keys, buffered_batches) = stored;

        files.sort_by(|left, right| {
            left.time_range
                .start
                .cmp(&right.time_range.start)
                .then_with(|| left.id.0.cmp(&right.id.0))
        });

        files.dedup_by(|left, right| left.id == right.id);

        Ok(Some(MetricSource {
            sample_columns,
            files,
            series_keys,
            buffered_batches,
        }))
    }

    async fn stored(
        &self,
        org_id: &Id,
        definition: Arc<StreamDefinition>,
        dataset_types: &[DatasetTypeId],
        window: TimeRange,
    ) -> Result<Stored> {
        let Some(source) = &self.catalog_source else {
            return self
                .stored_files(org_id, &definition.name, dataset_types, window)
                .await;
        };

        let snapshot = source
            .snapshot_stream(&definition, dataset_types, window)
            .await?;

        Ok((
            snapshot.files(),
            snapshot.series_keys(),
            snapshot.buffered_batches(),
        ))
    }

    /// The files alone, of an engine without a catalog.
    async fn stored_files(
        &self,
        org_id: &Id,
        stream: &str,
        dataset_types: &[DatasetTypeId],
        window: TimeRange,
    ) -> Result<Stored> {
        let lookups = dataset_types.iter().map(|dataset_type| {
            self.files.find_dataset(
                org_id,
                stream,
                StreamType::METRICS,
                dataset_type.clone(),
                window,
            )
        });

        let files = try_join_all(lookups).await?.into_iter().flatten().collect();

        Ok((files, HashMap::new(), Vec::new()))
    }
}

/// The stream as it is now, with what `read` gives for it. A definition seen before is read with
/// at once, next to asking for the current one, so that a query waits for the database once: they
/// hardly ever differ. When they do, what was read is dropped and read again. `None` when the
/// stream is gone.
async fn read_as_current<T, F>(
    remembered: Option<Arc<StreamDefinition>>,
    current: impl Future<Output = Result<StreamDefinition>>,
    read: impl Fn(Arc<StreamDefinition>) -> F,
) -> Result<Option<(Arc<StreamDefinition>, T)>>
where
    F: Future<Output = Result<T>>,
{
    let early = async {
        match &remembered {
            Some(definition) => Some(read(definition.clone()).await),
            None => None,
        }
    };

    let (current, early) = futures::join!(current, early);

    let current = match current {
        Ok(current) => current,
        Err(Error::NotFound(_)) => return Ok(None),
        Err(error) => return Err(error),
    };

    if let (Some(remembered), Some(early)) = (remembered, early)
        && remembered.id == current.id
        && remembered.updated_at == current.updated_at
    {
        return Ok(Some((remembered, early?)));
    }

    let current = Arc::new(current);
    let read = read(current.clone()).await?;

    Ok(Some((current, read)))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use domain::stream::Schema;

    use super::*;

    fn definition(updated_at: i64) -> StreamDefinition {
        StreamDefinition {
            id: Id::from_string("stream"),
            org_id: Id::from_string("org"),
            name: "metrics".into(),
            stream_type: StreamType::METRICS,
            schema: Schema { fields: Vec::new() },
            retention: None,
            created_at: TimestampMicros(1),
            updated_at: TimestampMicros(updated_at),
        }
    }

    /// What was read, as the version of the stream it was read with, and how often `read` ran.
    async fn read_with(
        remembered: Option<i64>,
        current: Result<StreamDefinition>,
    ) -> (Result<Option<i64>>, usize) {
        let reads = AtomicUsize::new(0);

        let read = read_as_current(
            remembered.map(|updated_at| Arc::new(definition(updated_at))),
            async { current },
            |definition| {
                reads.fetch_add(1, Ordering::Relaxed);
                async move { Ok(definition.updated_at.0) }
            },
        )
        .await;

        let read = read.map(|read| {
            read.map(|(definition, read)| {
                assert_eq!(definition.updated_at.0, read);
                read
            })
        });

        (read, reads.into_inner())
    }

    #[tokio::test]
    async fn a_stream_is_read_as_it_is_now() {
        let (read, reads) = read_with(None, Ok(definition(1))).await;
        assert_eq!((read.unwrap(), reads), (Some(1), 1), "not seen before");

        let (read, reads) = read_with(Some(1), Ok(definition(1))).await;
        assert_eq!((read.unwrap(), reads), (Some(1), 1), "unchanged");

        let (read, reads) = read_with(Some(1), Ok(definition(2))).await;
        assert_eq!((read.unwrap(), reads), (Some(2), 2), "changed since");

        let (read, _) = read_with(Some(1), Err(Error::not_found("stream"))).await;
        assert_eq!(read.unwrap(), None, "gone");

        let (read, _) = read_with(Some(1), Err(Error::unavailable("busy"))).await;
        assert!(matches!(read, Err(Error::Unavailable(_))), "{read:?}");
    }
}
