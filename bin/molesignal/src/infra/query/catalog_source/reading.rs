// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! What a snapshot reads of the streams it selects: their datasets, the buffers and the catalog.

use std::{collections::HashMap, sync::Arc};

use domain::storage::{
    CatalogSnapshot, DatasetSelection, DatasetState, DatasetTypeId, OrganizationScope,
    PhysicalDataset, PhysicalDatasetId, StreamDatasets,
};
use kernel::{Result, time::TimeRange};

use super::{CatalogQuerySource, StreamSnapshotSelection};
use crate::infra::intake::BufferedRecordBatch;

/// What [`CatalogQuerySource::read_catalog`] read: each selection's datasets, the buffers of every
/// dataset and the catalog's files.
pub(super) type CatalogRead = (
    Vec<Vec<(DatasetTypeId, PhysicalDataset)>>,
    HashMap<PhysicalDatasetId, Vec<BufferedRecordBatch>>,
    CatalogSnapshot,
);

impl CatalogQuerySource {
    /// The datasets each selection reads, their buffers and then, in this order, the catalog:
    /// rows committed between the two are in both and the checkpoints tell them apart. With
    /// `remembered`, streams seen before are not listed, and the answer is `None` when their
    /// datasets are no longer the ones remembered.
    pub(super) async fn read_catalog(
        &self,
        scope: &OrganizationScope,
        selections: &[StreamSnapshotSelection],
        time_range: TimeRange,
        remembered: bool,
    ) -> Result<Option<CatalogRead>> {
        let mut selected_by_stream = Vec::with_capacity(selections.len());
        let mut streams = Vec::with_capacity(selections.len());

        for selection in selections {
            if selection.dataset_types.is_empty() {
                selected_by_stream.push(Vec::new());
                continue;
            }

            let stream_id = &selection.stream.id;

            let known = remembered
                .then(|| self.datasets.get(stream_id.as_str()))
                .flatten();

            let available = match known {
                Some(known) => known,
                None => {
                    let listed = Arc::new(self.catalog.list_datasets(scope, stream_id).await?);
                    self.datasets
                        .insert(stream_id.as_str().to_owned(), listed.clone());
                    listed
                }
            };

            if remembered {
                streams.push(StreamDatasets {
                    stream_id: stream_id.clone(),
                    active: available
                        .iter()
                        .filter(|dataset| dataset.state == DatasetState::Active)
                        .map(|dataset| dataset.id.clone())
                        .collect(),
                });
            }

            selected_by_stream.push(select_datasets(&selection.dataset_types, &available));
        }

        let dataset_count: usize = selected_by_stream.iter().map(Vec::len).sum();
        let mut buffer_snapshots = HashMap::with_capacity(dataset_count);
        let mut dataset_ids = Vec::with_capacity(dataset_count);

        for (_, dataset) in selected_by_stream.iter().flatten() {
            if buffer_snapshots.contains_key(&dataset.id) {
                continue;
            }

            let buffers = self.buffers.snapshot_dataset(&dataset.id).await?;
            buffer_snapshots.insert(dataset.id.clone(), buffers);
            dataset_ids.push(dataset.id.clone());
        }

        // Nothing to read: a stream that was remembered without a dataset may have one by now.
        if dataset_ids.is_empty() {
            return Ok((!remembered).then(|| {
                (
                    selected_by_stream,
                    buffer_snapshots,
                    CatalogSnapshot::default(),
                )
            }));
        }

        let selection = DatasetSelection {
            dataset_ids,
            time_range,
            partition_shard: None,
        };

        let catalog = self
            .catalog
            .snapshot_if_current(scope, selection, &streams)
            .await?;

        Ok(catalog.map(|catalog| (selected_by_stream, buffer_snapshots, catalog)))
    }
}

fn select_datasets(
    requested: &[DatasetTypeId],
    available: &[PhysicalDataset],
) -> Vec<(DatasetTypeId, PhysicalDataset)> {
    requested
        .iter()
        .filter_map(|dataset_type| {
            available
                .iter()
                .find(|dataset| {
                    dataset.dataset_type == *dataset_type && dataset.state == DatasetState::Active
                })
                .cloned()
                .map(|dataset| (dataset_type.clone(), dataset))
        })
        .collect()
}
