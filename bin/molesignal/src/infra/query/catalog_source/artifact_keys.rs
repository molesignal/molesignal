// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Where the indexes a query may read of a segment lie: the sections of its ready index bundle,
//! built from its own primary file.

use std::collections::HashMap;

use domain::storage::DataSegment;

use super::StreamStorageSnapshot;
use crate::infra::storage::{
    filters::FilterRef,
    index_bundle::{self, SectionRef, sections},
    minute_counts::MinuteCountsKeys,
};

/// The index objects of every dataset of the snapshot.
impl StreamStorageSnapshot {
    pub fn tantivy_indexes(&self) -> HashMap<String, String> {
        self.datasets
            .iter()
            .flat_map(|dataset| dataset.tantivy_indexes.clone())
            .collect()
    }

    pub fn bloom_keys(&self) -> HashMap<String, String> {
        self.datasets
            .iter()
            .flat_map(|dataset| dataset.bloom_keys.clone())
            .collect()
    }

    pub fn filter_keys(&self) -> HashMap<String, FilterRef> {
        self.datasets
            .iter()
            .flat_map(|dataset| dataset.filter_keys.clone())
            .collect()
    }

    pub fn minute_count_keys(&self) -> HashMap<String, MinuteCountsKeys> {
        self.datasets
            .iter()
            .flat_map(|dataset| dataset.minute_count_keys.clone())
            .collect()
    }

    pub fn series_keys(&self) -> HashMap<String, SectionRef> {
        self.datasets
            .iter()
            .flat_map(|dataset| dataset.series_keys.clone())
            .collect()
    }
}

/// The segment's Tantivy index, in its ready index bundle: primary object key → bundle key.
pub(super) fn segment_tantivy_index(segment: &DataSegment) -> Option<(String, String)> {
    let bundle = index_bundle::ready_bundle(segment)?;

    bundle.section(sections::TANTIVY)?;

    Some((
        segment.primary.object.key.as_str().to_owned(),
        bundle.object.key.as_str().to_owned(),
    ))
}

/// Where the segment's own filters lie, in its ready index bundle: segment id → filters.
pub(super) fn segment_filter_key(segment: &DataSegment) -> Option<(String, FilterRef)> {
    let filters = index_bundle::filters(index_bundle::ready_bundle(segment)?)?;

    Some((segment.id.as_str().to_owned(), filters))
}

/// Where the segment's minute counts are kept: segment id → the section of its ready index bundle,
/// and the object of its sealed partition in `sealed` (by segment id), which holds them too unless
/// it could not be written.
pub(super) fn segment_minute_counts_keys(
    segment: &DataSegment,
    sealed: &HashMap<String, String>,
) -> Option<(String, MinuteCountsKeys)> {
    let bundle = index_bundle::ready_bundle(segment)?;
    let own = index_bundle::section(bundle, sections::MINUTE_COUNTS)?;
    let id = segment.id.as_str().to_owned();
    let sealed = sealed.get(&id).cloned();

    Some((id, MinuteCountsKeys { own, sealed }))
}

/// Where the segment's series lie, in its ready index bundle: segment id → section.
pub(super) fn segment_series_key(segment: &DataSegment) -> Option<(String, SectionRef)> {
    let bundle = index_bundle::ready_bundle(segment)?;
    let series = index_bundle::section(bundle, sections::SERIES_INDEX)?;

    Some((segment.id.as_str().to_owned(), series))
}
