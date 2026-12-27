// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Building a segment's index bundle from its rows, and writing it out.

use std::io::{self, Write};

use arrow::array::RecordBatch;
use bytes::Bytes;
use domain::{
    storage::{ArtifactSection, IndexTypeId, PhysicalDataset, type_id},
    stream::{Clustering, StreamDefinition},
};
use index_format::{BlobTypes, PuffinDirWriter, PuffinMeta, puffin::writer::PuffinBytesWriter};
use kernel::{Error, Result};

use super::{failure_reason, sections};
use crate::infra::{
    search::tantivy_index::TantivyArchiveBuilder,
    storage::{
        filters::{Filters, SegmentFilters},
        minute_counts::{MinuteCounts, MinuteCountsBuilder},
        parquet::writer::add_batch_docs,
        series_index::{SeriesIndex, SeriesIndexBuilder},
    },
};

/// A segment's index bundle while its rows arrive, in the storage order.
pub(crate) struct BundleBuilder {
    tantivy: TantivyBuild,
    filters: Option<SegmentFilters>,
    minute_counts: Option<MinuteCountsBuilder>,
    series: Option<SeriesIndexBuilder>,
}

impl BundleBuilder {
    /// The indexes a segment of `dataset` gets for rows of `stream`, its minute counts by the
    /// fields of `clustering`.
    pub(crate) fn new(
        stream: &StreamDefinition,
        dataset: &PhysicalDataset,
        clustering: Option<&Clustering>,
    ) -> Self {
        let tantivy = match wants_tantivy(dataset) {
            true => TantivyBuild::start(stream),
            false => TantivyBuild::Skipped,
        };

        Self {
            tantivy,
            filters: SegmentFilters::new(stream),
            minute_counts: MinuteCountsBuilder::new(stream, &dataset.dataset_type, clustering),
            series: SeriesIndexBuilder::new(&dataset.dataset_type),
        }
    }

    pub(crate) fn add(&mut self, stream: &StreamDefinition, batch: &RecordBatch) {
        self.tantivy.add(stream, batch);

        if let Some(filters) = self.filters.as_mut() {
            filters.add(batch);
        }

        if let Some(minute_counts) = self.minute_counts.as_mut() {
            minute_counts.add(batch);
        }

        if let Some(series) = self.series.as_mut() {
            series.add(batch);
        }
    }

    /// The parts of the bundle of the segment `segment`. The Tantivy index is committed here,
    /// on local disk and the CPU, so this runs off the async workers.
    pub(crate) fn finish(self, segment: &str) -> BundleParts {
        BundleParts {
            tantivy: self.tantivy.commit(),
            filters: self.filters.and_then(|filters| filters.finish(segment)),
            minute_counts: self.minute_counts.and_then(MinuteCountsBuilder::finish),
            series_index: self.series.and_then(SeriesIndexBuilder::finish),
        }
    }
}

/// A bundle written into a local file, which goes when this drops.
pub(crate) struct BundleFile {
    pub(crate) file: tempfile::NamedTempFile,
    pub(crate) written: Written,
    /// The segment's filters, which the filters of its sealed partition are made of.
    pub(crate) filters: Option<Filters>,
}

impl BundleBuilder {
    /// Finishes the bundle of the segment `segment` and writes it into a local file, off the async
    /// workers: neither the bundle nor the Tantivy index in it is held in memory.
    pub(crate) async fn write_file(self, segment: String) -> Result<BundleFile> {
        let file = tempfile::Builder::new()
            .prefix("molesignal-index-")
            .tempfile()
            .map_err(|error| Error::internal(format!("index bundle file: {error}")))?;

        let path = file.path().to_path_buf();

        let (written, filters) = tokio::task::spawn_blocking(move || {
            let parts = self.finish(&segment);

            let out = std::fs::File::create(&path)
                .map_err(|error| Error::internal(format!("index bundle file: {error}")))?;

            let written = parts.write(io::BufWriter::new(out));

            Ok::<_, Error>((written, parts.filters))
        })
        .await
        .map_err(|error| Error::internal(format!("index bundle join: {error}")))??;

        Ok(BundleFile {
            file,
            written,
            filters,
        })
    }
}

/// Whether the segments of `dataset` get a Tantivy index.
pub(crate) fn wants_tantivy(dataset: &PhysicalDataset) -> bool {
    dataset
        .index_policy
        .indexers
        .iter()
        .any(|index| index == &IndexTypeId::builtin(type_id::builtin::INDEX_TANTIVY))
}

/// The Tantivy index of the segment while its rows arrive.
enum TantivyBuild {
    Skipped,
    /// The stream has no indexed text column yet; the first batch decides.
    Waiting(TantivyArchiveBuilder),
    Building(TantivyArchiveBuilder),
    Failed(String),
}

impl TantivyBuild {
    fn start(stream: &StreamDefinition) -> Self {
        match TantivyArchiveBuilder::try_new(stream) {
            Ok(Some(builder)) => Self::Waiting(builder),
            Ok(None) => Self::Skipped,
            Err(error) => Self::Failed(failure_reason(&format!("tantivy builder: {error}"))),
        }
    }

    fn add(&mut self, stream: &StreamDefinition, batch: &RecordBatch) {
        let state = std::mem::replace(self, Self::Skipped);

        *self = match state {
            Self::Waiting(mut builder) | Self::Building(mut builder) => {
                match add_batch_docs(&mut builder, stream, batch) {
                    Ok(true) => Self::Building(builder),
                    Ok(false) => Self::Skipped,
                    Err(error) => Self::Failed(failure_reason(&error.to_string())),
                }
            }
            other => other,
        };
    }

    fn commit(self) -> Option<std::result::Result<PuffinDirWriter, String>> {
        match self {
            Self::Skipped | Self::Waiting(_) => None,
            Self::Failed(reason) => Some(Err(reason)),
            Self::Building(builder) => Some(
                builder
                    .commit_dir()
                    .map_err(|error| failure_reason(&format!("tantivy commit: {error}"))),
            ),
        }
    }
}

/// What goes into a segment's index bundle.
pub(crate) struct BundleParts {
    /// The committed Tantivy index, or why it could not be built; `None` when the segment gets
    /// none.
    pub(crate) tantivy: Option<std::result::Result<PuffinDirWriter, String>>,
    pub(crate) filters: Option<Filters>,
    pub(crate) minute_counts: Option<MinuteCounts>,
    pub(crate) series_index: Option<SeriesIndex>,
}

/// What writing a bundle came to.
pub(crate) enum Written {
    /// The segment has no index.
    Nothing,
    /// The bundle could not be built, for this reason.
    Failed(String),
    /// A bundle laid out as `sections` say.
    Bundle { sections: Vec<ArtifactSection> },
}

impl BundleParts {
    /// Writes the bundle into `out`. A section that cannot be encoded is left out; a Tantivy index
    /// that could not be built fails the whole bundle, which is then rebuilt with it.
    pub(crate) fn write(&self, out: impl Write) -> Written {
        match self.try_write(out) {
            Ok(written) => written,
            Err(error) => Written::Failed(failure_reason(&error.to_string())),
        }
    }

    fn try_write(&self, mut out: impl Write) -> Result<Written> {
        let tantivy = match &self.tantivy {
            Some(Err(reason)) => return Ok(Written::Failed(reason.clone())),
            Some(Ok(dir)) => Some(dir),
            None => None,
        };

        let (blobs, filters_head) = self.encoded();

        if blobs.is_empty() && tantivy.is_none() {
            return Ok(Written::Nothing);
        }

        let named = blobs
            .iter()
            .map(|(name, bytes)| (*name, bytes.as_ref()))
            .collect::<Vec<_>>();

        let meta = match tantivy {
            Some(dir) => {
                dir.write_puffin(&mut out, &named)
                    .map_err(|error| Error::internal(format!("write index bundle: {error}")))?
                    .1
            }
            None => sections_alone(&mut out, &named)
                .map_err(|error| Error::internal(format!("write index bundle: {error}")))?,
        };

        out.flush()
            .map_err(|error| Error::internal(format!("write index bundle: {error}")))?;

        Ok(Written::Bundle {
            sections: catalog_sections(&meta, filters_head),
        })
    }

    /// The sections besides Tantivy, encoded, and how many bytes of the filters
    /// [`Filters::decode_head`] needs.
    fn encoded(&self) -> (Vec<(&'static str, Bytes)>, Option<u64>) {
        let mut blobs = Vec::new();
        let mut filters_head = None;

        if let Some(filters) = &self.filters {
            match filters.encode_split() {
                Ok((bytes, head)) => {
                    filters_head = Some(head as u64);
                    blobs.push((sections::FILTERS, bytes));
                }
                Err(error) => tracing::warn!(%error, "segment filters not encoded"),
            }
        }

        if let Some(counts) = &self.minute_counts {
            match counts.encode() {
                Ok(bytes) => blobs.push((sections::MINUTE_COUNTS, bytes)),
                Err(error) => tracing::warn!(%error, "minute counts not encoded"),
            }
        }

        if let Some(series) = &self.series_index {
            match series.encode() {
                Ok(bytes) => blobs.push((sections::SERIES_INDEX, bytes)),
                Err(error) => tracing::warn!(%error, "series index not encoded"),
            }
        }

        (blobs, filters_head)
    }
}

/// A bundle of `sections` without a Tantivy index.
fn sections_alone(out: impl Write, sections: &[(&str, &[u8])]) -> anyhow::Result<PuffinMeta> {
    let mut writer = PuffinBytesWriter::new(out);

    for (name, bytes) in sections {
        writer.add_blob(bytes, BlobTypes::SectionV1, *name)?;
    }

    writer.finish()
}

/// Where each section of a bundle with the directory `meta` lies, as the catalog records it. The
/// filters' blob is two sections, split `filters_head` bytes in; the Tantivy files are one.
fn catalog_sections(meta: &PuffinMeta, filters_head: Option<u64>) -> Vec<ArtifactSection> {
    let section = |name: &str, offset: u64, length: u64| ArtifactSection {
        name: name.to_owned(),
        offset,
        length,
    };

    let mut found = Vec::new();
    let mut tantivy: Option<(u64, u64)> = None;

    for blob in &meta.blobs {
        let end = blob.offset + blob.length;

        if blob.blob_type != BlobTypes::SectionV1 {
            tantivy = Some(tantivy.map_or((blob.offset, end), |(start, last)| {
                (start.min(blob.offset), last.max(end))
            }));
            continue;
        }

        let name = blob
            .properties
            .get("blob_tag")
            .map(String::as_str)
            .unwrap_or_default();

        match filters_head.filter(|_| name == sections::FILTERS) {
            Some(head) => {
                found.push(section(sections::FILTERS, blob.offset, head));

                if head < blob.length {
                    found.push(section(
                        sections::GRAM_SLICES,
                        blob.offset + head,
                        blob.length - head,
                    ));
                }
            }
            None => found.push(section(name, blob.offset, blob.length)),
        }
    }

    if let Some((start, end)) = tantivy {
        found.push(section(sections::TANTIVY, start, end - start));
    }

    found
}
