// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! A metric segment's series index: which series its file holds and which rows are each one's.
//!
//! A metrics file keeps the rows of a series together, newest first (see
//! [`storage_sort_column_names`]), so a series is a run of rows. The index lists the runs in file
//! order with the labels of each, and the times of its samples when the series share them. A PromQL
//! selector is matched against the labels here, once per series, and then reads exactly the rows it
//! selects, of those in its window: no label column is decoded, and no row is compared with the one
//! before to find where a series ends.
//!
//! The index only spares work. A segment without one, because its series are too short to be worth
//! it or the object could not be written, is read by its label columns.
//!
//! [`storage_sort_column_names`]: super::parquet::partition::storage_sort_column_names

use std::ops::Range;

use bytes::{BufMut, Bytes, BytesMut};
use kernel::{Error, Result};
use serde::{Deserialize, Serialize};

mod build;
mod cache;
mod times;

pub use build::SeriesIndexBuilder;
pub use cache::SeriesIndexCache;
pub use times::RowsWithin;
use times::SeriesTimes;

/// Format of the objects written now.
pub const FORMAT_VERSION: u32 = 1;

/// Largest decompressed object read back: about ten million series of ten labels.
const MAX_DECODED_BYTES: usize = 512 * 1024 * 1024;

const MAGIC: &[u8; 4] = b"MSSI";

/// Tells a series from every other: a hash of its metric name and labels, wide enough that two
/// series never share one.
pub type SeriesKey = u128;

/// The key of the series of `metric` with `labels`, which come in order of name. `buffer` is
/// scratch space, reused from one call to the next.
pub fn series_key<'a>(
    metric: &str,
    labels: impl Iterator<Item = (&'a str, &'a str)>,
    buffer: &mut Vec<u8>,
) -> SeriesKey {
    buffer.clear();

    for text in std::iter::once(metric).chain(labels.flat_map(|(name, value)| [name, value])) {
        buffer.extend_from_slice(&(text.len() as u32).to_le_bytes());
        buffer.extend_from_slice(text.as_bytes());
    }

    let hash = blake3::hash(buffer);
    let mut key = [0; 16];
    key.copy_from_slice(&hash.as_bytes()[..16]);
    SeriesKey::from_le_bytes(key)
}

/// What a series' samples mean to `rate` and the like (see `MetricSampleMetadata`), when every row
/// of the series says the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SeriesSemantics {
    /// Cumulative and monotonic, or saying nothing: a Prometheus counter or gauge.
    Counter,
    /// Cumulative, and may go down.
    UpDown,
    /// Deltas, or rows that differ: the metadata columns tell, row by row.
    PerRow,
}

/// A column that tells series apart: the metric name or a label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeriesColumn {
    name: String,
    /// Its distinct values, in order of first appearance.
    values: Vec<String>,
    /// For each series the place of its value, or the number of values when it has none.
    ids: Vec<u32>,
}

impl SeriesColumn {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn values(&self) -> &[String] {
        &self.values
    }

    /// The place of the series' value in [`values`](Self::values), or their number for none.
    pub fn id(&self, series: usize) -> usize {
        self.ids[series] as usize
    }

    pub fn value(&self, series: usize) -> Option<&str> {
        self.values.get(self.id(series)).map(String::as_str)
    }
}

/// The object's content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Stored {
    metric: SeriesColumn,
    /// By name.
    labels: Vec<SeriesColumn>,
    /// Rows of each series, in file order.
    rows: Vec<u32>,
    semantics: Vec<SeriesSemantics>,
    /// The time of every row, when the series share their times.
    times: Option<SeriesTimes>,
}

impl Stored {
    /// Every series has rows, a meaning and a known value or none in each column, and a time for
    /// each row if there are times.
    fn consistent(&self) -> bool {
        let series = self.rows.len();

        self.semantics.len() == series
            && self
                .times
                .as_ref()
                .is_none_or(|times| times.consistent(&self.rows))
            && self.labels.is_sorted_by(|a, b| a.name < b.name)
            && std::iter::once(&self.metric)
                .chain(&self.labels)
                .all(|column| {
                    column.ids.len() == series
                        && column
                            .ids
                            .iter()
                            .all(|id| *id as usize <= column.values.len())
                })
    }
}

/// The series of one segment, in the order of their rows in its file.
#[derive(Debug, PartialEq, Eq)]
pub struct SeriesIndex {
    stored: Stored,
    /// The first row of each series, and the file's rows last.
    starts: Vec<u64>,
    keys: Vec<SeriesKey>,
    /// The series of each metric, which follow each other in the file: the place of its name and
    /// their range.
    metrics: Vec<(u32, Range<usize>)>,
}

impl SeriesIndex {
    fn new(stored: Stored) -> Self {
        let mut starts = Vec::with_capacity(stored.rows.len() + 1);
        let mut start = 0;

        for rows in &stored.rows {
            starts.push(start);
            start += u64::from(*rows);
        }

        starts.push(start);

        let mut buffer = Vec::new();

        let keys = (0..stored.rows.len())
            .map(|series| {
                series_key(
                    stored.metric.value(series).unwrap_or_default(),
                    labels_of(&stored.labels, series),
                    &mut buffer,
                )
            })
            .collect();

        let mut metrics: Vec<(u32, Range<usize>)> = Vec::new();

        for (series, id) in stored.metric.ids.iter().enumerate() {
            match metrics.last_mut() {
                Some((last, range)) if last == id => range.end = series + 1,
                _ => metrics.push((*id, series..series + 1)),
            }
        }

        Self {
            stored,
            starts,
            keys,
            metrics,
        }
    }

    /// How many series the file holds.
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// The rows of the whole file.
    pub fn file_rows(&self) -> u64 {
        self.starts.last().copied().unwrap_or_default()
    }

    /// The rows of the series in the file.
    pub fn rows(&self, series: usize) -> Range<u64> {
        self.starts[series]..self.starts[series + 1]
    }

    pub fn key(&self, series: usize) -> SeriesKey {
        self.keys[series]
    }

    pub fn semantics(&self, series: usize) -> SeriesSemantics {
        self.stored.semantics[series]
    }

    /// Whether [`times`](Self::times) has the time of every row.
    pub fn has_times(&self) -> bool {
        self.stored.times.is_some()
    }

    /// The time of each row of the series, newest first, unless the time column has to be read.
    pub fn times(&self, series: usize) -> Option<&[i64]> {
        self.stored.times.as_ref().map(|times| times.of(series))
    }

    /// Which rows of each series, counted from its first, are later than `start` and not later
    /// than `end`; `None` when the time column has to be read to know.
    pub fn rows_within(&self, start: i64, end: i64) -> Option<RowsWithin<'_>> {
        let times = self.stored.times.as_ref()?;
        Some(times.within(start, end))
    }

    /// The metric name of each series.
    pub fn metric(&self) -> &SeriesColumn {
        &self.stored.metric
    }

    /// The series of each metric, as ranges in file order.
    pub fn metrics(&self) -> impl Iterator<Item = (&str, Range<usize>)> {
        self.metrics.iter().filter_map(|(id, range)| {
            let name = self.stored.metric.values.get(*id as usize)?;
            Some((name.as_str(), range.clone()))
        })
    }

    /// The label columns, by name.
    pub fn label_columns(&self) -> &[SeriesColumn] {
        &self.stored.labels
    }

    /// The labels the series has, by name.
    pub fn labels(&self, series: usize) -> impl Iterator<Item = (&str, &str)> {
        labels_of(&self.stored.labels, series)
    }

    /// Bytes the index holds in memory.
    pub fn weight(&self) -> usize {
        let columns = std::iter::once(&self.stored.metric)
            .chain(&self.stored.labels)
            .map(|column| {
                let values = column
                    .values
                    .iter()
                    .map(|value| value.len() + 24)
                    .sum::<usize>();

                values + column.ids.len() * 4
            })
            .sum::<usize>();

        let times = self.stored.times.as_ref().map_or(0, SeriesTimes::weight);

        columns + times + self.len() * (16 + 8 + 4 + 1)
    }

    /// The object: the magic, the length of the series in CBOR, then that CBOR compressed with zstd.
    pub fn encode(&self) -> Result<Bytes> {
        let mut cbor = Vec::new();

        ciborium::into_writer(&self.stored, &mut cbor)
            .map_err(|error| Error::internal(format!("encode series index: {error}")))?;

        let compressed = zstd::bulk::compress(&cbor, 3)
            .map_err(|error| Error::internal(format!("compress series index: {error}")))?;

        let mut out = BytesMut::with_capacity(MAGIC.len() + 8 + compressed.len());
        out.put_slice(MAGIC);
        out.put_u64_le(cbor.len() as u64);
        out.put_slice(&compressed);
        Ok(out.freeze())
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let invalid = || Error::internal("series index object is invalid");
        let rest = bytes.strip_prefix(MAGIC.as_slice()).ok_or_else(invalid)?;
        let (length, compressed) = rest.split_first_chunk::<8>().ok_or_else(invalid)?;

        let length = usize::try_from(u64::from_le_bytes(*length))
            .ok()
            .filter(|length| *length <= MAX_DECODED_BYTES)
            .ok_or_else(invalid)?;

        let cbor = zstd::bulk::decompress(compressed, length)
            .map_err(|error| Error::internal(format!("decompress series index: {error}")))?;

        let stored: Stored = ciborium::from_reader(cbor.as_slice())
            .map_err(|error| Error::internal(format!("decode series index: {error}")))?;

        stored
            .consistent()
            .then(|| Self::new(stored))
            .ok_or_else(invalid)
    }
}

fn labels_of(columns: &[SeriesColumn], series: usize) -> impl Iterator<Item = (&str, &str)> {
    columns
        .iter()
        .filter_map(move |column| column.value(series).map(|value| (column.name(), value)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, values: &[&str], ids: &[u32]) -> SeriesColumn {
        SeriesColumn {
            name: name.into(),
            values: values.iter().map(ToString::to_string).collect(),
            ids: ids.to_vec(),
        }
    }

    fn stored() -> Stored {
        Stored {
            metric: column("metric_name", &["up", "load"], &[0, 0, 1]),
            labels: vec![
                column("host", &["b", "a"], &[0, 1, 1]),
                column("zone", &["x"], &[1, 0, 0]),
            ],
            rows: vec![3, 4, 5],
            semantics: vec![SeriesSemantics::Counter; 3],
            times: None,
        }
    }

    #[test]
    fn a_series_has_its_rows_and_the_labels_it_carries() {
        let index = SeriesIndex::new(stored());

        assert_eq!((index.len(), index.file_rows()), (3, 12));
        assert_eq!(index.rows(1), 3..7);
        assert_eq!(index.metric().value(2), Some("load"));
        assert_eq!(
            index.metrics().collect::<Vec<_>>(),
            [("up", 0..2), ("load", 2..3)]
        );
        assert_eq!(index.labels(0).collect::<Vec<_>>(), [("host", "b")]);
        assert_eq!(
            index.labels(2).collect::<Vec<_>>(),
            [("host", "a"), ("zone", "x")]
        );
    }

    /// The key is the same wherever the series is met, and moves with the metric, a label's name
    /// or value, and where one ends and the next begins.
    #[test]
    fn a_key_follows_the_metric_and_the_labels() {
        let mut buffer = Vec::new();
        let mut key = |metric: &str, labels: &[(&str, &str)]| {
            series_key(metric, labels.iter().copied(), &mut buffer)
        };

        let first = key("up", &[("host", "a"), ("zone", "x")]);

        assert_eq!(SeriesIndex::new(stored()).key(1), first);

        for other in [
            key("load", &[("host", "a"), ("zone", "x")]),
            key("up", &[("host", "a")]),
            key("up", &[("host", "a"), ("zone", "")]),
            key("up", &[("host", "ax"), ("zone", "")]),
            key("up", &[("host", "azone"), ("", "x")]),
        ] {
            assert_ne!(first, other);
        }
    }

    #[test]
    fn an_index_comes_back_as_it_was_written() {
        let index = SeriesIndex::new(stored());
        let bytes = index.encode().unwrap();

        assert_eq!(SeriesIndex::decode(&bytes).unwrap(), index);
        assert!(SeriesIndex::decode(&bytes[1..]).is_err());
    }

    #[test]
    fn an_inconsistent_index_is_refused() {
        let broken = [
            Stored {
                rows: vec![3, 4],
                ..stored()
            },
            Stored {
                metric: column("metric_name", &["up"], &[0, 0, 2]),
                ..stored()
            },
            Stored {
                labels: vec![
                    column("zone", &["x"], &[0, 0, 0]),
                    column("host", &["a"], &[0, 0, 0]),
                ],
                ..stored()
            },
        ];

        for stored in broken {
            let bytes = SeriesIndex::new_unchecked_for_test(stored)
                .encode()
                .unwrap();
            assert!(SeriesIndex::decode(&bytes).is_err());
        }
    }

    impl SeriesIndex {
        /// Only for encoding: nothing else may be asked of an inconsistent index.
        fn new_unchecked_for_test(stored: Stored) -> Self {
            Self {
                stored,
                starts: Vec::new(),
                keys: Vec::new(),
                metrics: Vec::new(),
            }
        }
    }
}
