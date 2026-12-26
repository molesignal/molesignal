// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Rebuilding everything a segment's primary file is indexed into under its stream's current
//! index settings, in one read of the file: its index bundle, its file-level filters and its
//! column statistics. Segments written before an existing field's index changed are rebuilt this
//! way.

use std::sync::Arc;

use domain::{
    storage::{Artifact, ColumnStats, DataSegment, PhysicalDataset},
    stream::StreamDefinition,
};
use futures::StreamExt;
use kernel::{Error, Result};
use object_store::ObjectStore;

use crate::infra::{
    search::tantivy_index::TIMESTAMP_FIELD,
    storage::{
        filters::{Filters, SegmentFilters},
        index_bundle::{BundleBuilder, BundleTarget},
        parquet::{
            reader::{ParquetReader, ReadOptions},
            writer::column_stats::{ColumnStatsBuilder, stats_columns},
        },
    },
};

/// What a segment's rebuild under its stream's current index settings made.
pub(crate) struct Reindexed {
    /// The new index bundle, when one was asked for and the segment has anything to index.
    pub bundle: Option<Artifact>,
    /// The segment's file-level filters, which the filters of its sealed partition are made of.
    pub filters: Option<Filters>,
    /// The segment's column statistics, with the time they were rebuilt; its sharding stays.
    pub stats: ColumnStats,
}

/// Reads `segment`'s primary file from `source` and rebuilds its indexes under `stream`'s current
/// settings; with `bundle`, its index bundle too, uploaded to `origin`. The file is read a row
/// group at a time: all of its columns for a bundle, else only those the statistics and filters
/// need.
pub(crate) async fn reindex_segment(
    source: Arc<dyn ObjectStore>,
    origin: Arc<dyn ObjectStore>,
    stream: &StreamDefinition,
    dataset: &PhysicalDataset,
    segment: &DataSegment,
    bundle: bool,
) -> Result<Reindexed> {
    let mut builder =
        bundle.then(|| BundleBuilder::new(stream, dataset, Some(&segment.column_stats.clustering)));

    let mut filters = match bundle {
        true => None,
        false => SegmentFilters::new(stream),
    };

    let mut stats = ColumnStatsBuilder::new(stream);

    let columns = stats_columns(stream)
        .into_iter()
        .chain([TIMESTAMP_FIELD.to_owned()])
        .collect::<Vec<_>>();

    let columns = columns.iter().map(String::as_str).collect::<Vec<_>>();

    let options = match bundle {
        true => ReadOptions::new(),
        false => ReadOptions::new().with_columns(&columns),
    };

    let mut batches = ParquetReader::new(source.clone())
        .stream_from_store(source, segment.primary.object.key.as_str(), options)
        .await?;

    let mut rows = 0_usize;

    while let Some(batch) = batches.next().await {
        let batch = batch?;
        rows += batch.num_rows();

        if let Some(builder) = builder.as_mut() {
            builder.add(stream, &batch);
        }

        if let Some(filters) = filters.as_mut() {
            filters.add(&batch);
        }

        stats.add(stream, &batch);
    }

    if rows == 0 {
        return Err(Error::internal(
            "primary artifact contained no record batches",
        ));
    }

    let mut stats = stats.finish();
    stats.partitions = segment.column_stats.partitions.clone();
    stats.clustering = segment.column_stats.clustering.clone();

    let Some(builder) = builder else {
        return Ok(Reindexed {
            bundle: None,
            filters: filters.and_then(|filters| filters.finish(segment.id.as_str())),
            stats,
        });
    };

    let built = builder.write_file(segment.id.to_string()).await?;

    let target = BundleTarget {
        organization_id: &dataset.organization_id,
        stream_type: stream.stream_type,
        dataset_id: &dataset.id,
        partition: &segment.partition,
        segment_id: &segment.id,
        primary: &segment.primary,
    };

    let bundle = target
        .upload_file(origin, built.written, built.file.path())
        .await?;

    Ok(Reindexed {
        bundle,
        filters: built.filters,
        stats,
    })
}
