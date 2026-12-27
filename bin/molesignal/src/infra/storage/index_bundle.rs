// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! A segment's index bundle: one object beside its primary file holding every index built from
//! it, each a section of a Puffin file.
//!
//! - the file-level filters of the segment's `bloom` and `ngram` fields, in two sections: the
//!   filters and the directory of the block filters ([`sections::FILTERS`]), then the slices of
//!   the block filters ([`sections::GRAM_SLICES`]), which a query reads a few hundred bytes at a
//!   time where they lie (see [`crate::infra::storage::filters`]);
//! - the segment's minute counts ([`sections::MINUTE_COUNTS`], see
//!   [`crate::infra::storage::minute_counts`]);
//! - a metric segment's series ([`sections::SERIES_INDEX`], see
//!   [`crate::infra::storage::series_index`]);
//! - the segment's Tantivy index ([`sections::TANTIVY`]): its files, as a Tantivy archive alone
//!   would hold them, after the other sections, so the small blobs it is opened with stay next to
//!   the footer.
//!
//! The catalog records where each section lies (`Artifact::sections`), so a reader of one section
//! reads its bytes alone, with no read of the directory first; Tantivy reads the Puffin footer as
//! it always did. The bundle is written and rebuilt whole: a new index or a new format of one is
//! a new bundle under a new artifact, swapped for the old one in the catalog. Indexes only spare
//! queries work, so a segment whose bundle cannot be built is published without one and read
//! from its primary file.

use std::ops::Range;

use bytes::Bytes;
use domain::storage::{Artifact, ArtifactRole, ArtifactState, DataSegment, type_id};
use object_store::{ObjectStore, ObjectStoreExt, path::Path};

use crate::infra::storage::filters::FilterRef;

mod build;
mod publish;

pub(crate) use build::{BundleBuilder, BundleParts, Written, wants_tantivy};
pub(crate) use publish::BundleTarget;

/// Format of the bundles written now; bumped whenever the format of any section changes,
/// Tantivy's included. Bundles of an older format are rebuilt by
/// [`crate::infra::storage::index_rebuild`] and not read.
pub const FORMAT_VERSION: u32 = 1;

/// The names the catalog records a bundle's sections by.
pub mod sections {
    pub const FILTERS: &str = "filters";
    pub const GRAM_SLICES: &str = "gram_slices";
    pub const MINUTE_COUNTS: &str = "minute_counts";
    pub const SERIES_INDEX: &str = "series_index";
    pub const TANTIVY: &str = "tantivy";
}

/// Where one section lies: bytes `range` of the object at `key`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SectionRef {
    pub key: String,
    pub range: Range<u64>,
}

impl SectionRef {
    /// The whole object at `key`, of `size` bytes.
    pub fn whole(key: impl Into<String>, size: u64) -> Self {
        Self {
            key: key.into(),
            range: 0..size,
        }
    }

    pub async fn read(&self, store: &dyn ObjectStore) -> object_store::Result<Bytes> {
        store
            .get_range(&Path::from(self.key.as_str()), self.range.clone())
            .await
    }
}

/// `segment`'s ready index bundle, built from its primary file in the current format.
pub fn ready_bundle(segment: &DataSegment) -> Option<&Artifact> {
    let primary = &segment.primary;

    let readable = primary.role == ArtifactRole::PrimaryData
        && primary.state == ArtifactState::Ready
        && primary.artifact_type.as_str() == type_id::builtin::ARTIFACT_PARQUET
        && primary.format_version == 1
        && segment.schema_fingerprint == primary.schema_fingerprint;

    if !readable {
        return None;
    }

    segment.auxiliaries.iter().find(|artifact| {
        artifact.role == ArtifactRole::Index
            && artifact.state == ArtifactState::Ready
            && artifact.artifact_type.as_str() == type_id::builtin::ARTIFACT_INDEX
            && artifact.format_version == FORMAT_VERSION
            && artifact.source_artifact_id.as_ref() == Some(&primary.id)
            && artifact.source_checksum.as_ref() == Some(&primary.object.checksum)
            && artifact.schema_fingerprint == primary.schema_fingerprint
    })
}

/// Where the section `name` of `bundle` lies, if it has one.
pub fn section(bundle: &Artifact, name: &str) -> Option<SectionRef> {
    bundle.section(name).map(|section| SectionRef {
        key: bundle.object.key.as_str().to_owned(),
        range: section.range(),
    })
}

/// `error` cut to the length the catalog keeps of a failure.
pub(crate) fn failure_reason(error: &str) -> String {
    error.chars().take(1024).collect()
}

/// Where the filters of `bundle` lie, if it has any.
pub fn filters(bundle: &Artifact) -> Option<FilterRef> {
    let head = bundle.section(sections::FILTERS)?;

    let slices = bundle
        .section(sections::GRAM_SLICES)
        .map_or(0, |slices| slices.length);

    Some(FilterRef {
        key: bundle.object.key.as_str().to_owned(),
        head: Some((head.offset, head.length)),
        len: head.length + slices,
    })
}
