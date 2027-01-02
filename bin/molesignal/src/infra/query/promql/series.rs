// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

use arrow::array::{BooleanArray, Int64Array};
use domain::metrics::{
    METRIC_MONOTONIC_FIELD, METRIC_NAME_FIELD, METRIC_START_TIME_UNIX_NANO_FIELD,
    METRIC_TEMPORALITY_FIELD,
};

use super::*;

mod columns;
mod labels;
mod merge;
mod parts;
mod runs;

use std::{
    hash::{BuildHasherDefault, Hasher},
    ops::Range,
};

use columns::{MatcherColumns, label_columns, same_series_columns};
use labels::SeriesLabels;
pub(super) use parts::{Joined, SeriesParts, TimesOf};
pub(super) use runs::{RunTimes, RunValues};

use crate::infra::storage::series_index::{SeriesIndex, SeriesKey, series_key};

/// 把 record batches 按 (指标名 + matchers 过滤) + (labels 分组) 转 Vec<Series>。
///
/// 逐行读的路径（文件没有 series 索引，或样本还在内存里）：每行只做「时间裁剪 → 指标名与 matcher 直读列值 → series key 查表」三件事，
/// 被过滤掉的行不构建 LabelSet；命中行也只在首次见到该 label 组合时构建一次。选择器的 series
/// 一律带上 `__name__`；函数、算术与聚合在各自求值处按 PromQL 语义去掉它（见 `metric_name`）。
/// 物化样本总数超过 `max_samples` 时直接报错（matrix 上限），提示收窄窗口。
/// Scans fold batches through [`SeriesBuilder`] as they read them; this gathers ready batches.
#[cfg(test)]
pub(super) fn batches_to_series(
    batches: &[RecordBatch],
    matchers: &Matchers,
    filter: &MetricFilter,
    start_us: i64,
    end_us: i64,
    max_samples: usize,
) -> Result<Vec<Series>> {
    let mut builder = SeriesBuilder::<Series>::new(matchers, filter, start_us, end_us, max_samples);

    for batch in batches {
        builder.push(batch)?;
    }

    Ok(into_series(builder.finish(None)))
}

/// What a scan keeps of one series' samples: the samples themselves ([`Series`]), or what a
/// function needs of them, folded as they are read.
pub(super) trait SeriesSink: Default {
    /// Whether the samples are kept, so that `[querier].max_scan_rows` bounds the rows read.
    const MATERIALIZES: bool;

    /// The samples' worth of memory a new series holds before its first sample, charged to the
    /// query's budget.
    const SERIES_COST: usize;

    /// Takes the next sample read for the series, in the order the scan reads them, and returns
    /// how many samples' worth of memory it added. `bound` is at or before every sample the scan
    /// has still to read after this file.
    fn push(&mut self, sample: (i64, f64), metadata: MetricSampleMetadata, bound: i64) -> usize;

    /// Takes the next samples read for the series, which share `metadata`, as [`push`](Self::push)
    /// takes each.
    fn push_run(
        &mut self,
        times: &[i64],
        values: &[f64],
        metadata: MetricSampleMetadata,
        bound: i64,
    ) -> usize {
        times
            .iter()
            .zip(values)
            .map(|(time, value)| self.push((*time, *value), metadata, bound))
            .sum()
    }

    /// Takes the samples of `series` of `index` whose times are `times` of those the index holds
    /// for it, newest first, as [`push_run`](Self::push_run) takes them.
    fn push_indexed(
        &mut self,
        index: &Arc<SeriesIndex>,
        series: usize,
        times: Range<usize>,
        values: &[f64],
        metadata: MetricSampleMetadata,
        bound: i64,
    ) -> usize {
        let times = &index.times(series).unwrap_or_default()[times];
        self.push_run(times, values, metadata, bound)
    }

    /// Says that the next `samples` samples pushed are what the file being read holds of the
    /// series, so that a sink keeping them can make room for them all at once.
    fn reserve(&mut self, _samples: usize) {}

    /// The samples' worth of memory the sink holds besides [`SERIES_COST`](Self::SERIES_COST).
    fn held(&self) -> usize {
        0
    }

    /// Closes what one file, or the buffered batches, gave the series; `bound` is as for `push`.
    /// Returns how many samples' worth of memory it gave back, or `None` when the series can no
    /// longer be folded: a sample came before what was folded.
    fn seal(&mut self, _bound: i64) -> Option<usize> {
        Some(0)
    }

    /// Called once the scan has read everything.
    fn finish(&mut self) {}

    /// Joins `later`, what the files read next gave the series, sealed. A sink that folds is only
    /// given files whose samples all come after this one's. False when the series can no longer be
    /// folded.
    fn then(&mut self, later: Self) -> bool;
}

impl SeriesSink for Series {
    const MATERIALIZES: bool = true;
    const SERIES_COST: usize = 0;

    fn push(&mut self, sample: (i64, f64), metadata: MetricSampleMetadata, _bound: i64) -> usize {
        self.push_sample(sample, metadata);
        1
    }

    fn push_run(
        &mut self,
        times: &[i64],
        values: &[f64],
        metadata: MetricSampleMetadata,
        _bound: i64,
    ) -> usize {
        let run = times.iter().copied().zip(values.iter().copied());

        if self.sample_metadata.is_empty() && metadata == MetricSampleMetadata::default() {
            self.samples.extend(run);
        } else {
            self.samples.reserve(times.len());

            for sample in run {
                self.push_sample(sample, metadata);
            }
        }

        times.len()
    }

    fn held(&self) -> usize {
        self.samples.len()
    }

    /// Later samples follow the earlier ones: a time read twice keeps the value read last once
    /// the samples are sorted.
    fn then(&mut self, mut later: Self) -> bool {
        if self.samples.is_empty() {
            self.samples = later.samples;
            self.sample_metadata = later.sample_metadata;
            return true;
        }

        if !self.sample_metadata.is_empty() || !later.sample_metadata.is_empty() {
            self.sample_metadata
                .resize(self.samples.len(), MetricSampleMetadata::default());
            later
                .sample_metadata
                .resize(later.samples.len(), MetricSampleMetadata::default());
            self.sample_metadata.append(&mut later.sample_metadata);
        }

        self.samples.append(&mut later.samples);
        true
    }

    /// Sorts the samples by time, keeping the value read last for a repeated timestamp. A file
    /// keeps a series' rows newest first: once each such run is turned, the runs of files joined
    /// in order of time are sorted already, each time once, and nothing is left to sort.
    fn finish(&mut self) {
        // Samples in order already, as the parts of files turned when sealed join, have no run
        // to turn.
        if self.samples.is_sorted_by(|a, b| a.0 < b.0) {
            return;
        }

        turn_newest_first_runs(&mut self.samples, &mut self.sample_metadata);

        if self.samples.is_sorted_by(|a, b| a.0 < b.0) {
            return;
        }

        if !self.sample_metadata.is_empty() {
            debug_assert_eq!(self.samples.len(), self.sample_metadata.len());

            let mut combined = self
                .samples
                .drain(..)
                .zip(self.sample_metadata.drain(..))
                .collect::<Vec<_>>();

            combined.sort_by_key(|(sample, _)| sample.0);
            combined.dedup_by(|later, kept| keep_later(later, kept, |(sample, _)| sample.0));
            (self.samples, self.sample_metadata) = combined.into_iter().unzip();
            return;
        }

        // Multiple batches can contain the same series/timestamp (for example
        // retrying an intake). Keep the most recently materialized value so a
        // duplicate point cannot create a zero-duration or artificial reset.
        self.samples.sort_by_key(|&(t, _)| t);
        self.samples
            .dedup_by(|later, kept| keep_later(later, kept, |sample| sample.0));
    }
}

/// Reverses in place every run of samples in strictly decreasing time, with their metadata, if
/// any. Two samples of one time are never in one such run, so the order of those that share a time,
/// which decides the one kept, stays as read.
fn turn_newest_first_runs(samples: &mut [(i64, f64)], metadata: &mut [MetricSampleMetadata]) {
    let mut start = 0;

    while start < samples.len() {
        let mut end = start + 1;

        while end < samples.len() && samples[end].0 < samples[end - 1].0 {
            end += 1;
        }

        if end - start > 1 {
            samples[start..end].reverse();

            if let Some(metadata) = metadata.get_mut(start..end) {
                metadata.reverse();
            }
        }

        start = end;
    }
}

/// For `dedup_by` over sorted samples: whether `later` has the time of `kept`, which then takes
/// its place, so that of the samples of one time the one read last is kept.
fn keep_later<T: Copy>(later: &mut T, kept: &mut T, time: impl Fn(&T) -> i64) -> bool {
    let same = time(later) == time(kept);

    if same {
        *kept = *later;
    }

    same
}

/// The series a materializing scan finished, with their labels.
pub(super) fn into_series(scanned: Vec<(LabelSet, Series)>) -> Vec<Series> {
    scanned
        .into_iter()
        .map(|(labels, series)| Series { labels, ..series })
        .collect()
}

/// One series of a scan: its key, its labels and what is kept of its samples.
pub(super) struct Keyed<S> {
    key: SeriesKey,
    labels: SeriesLabels,
    sink: S,
}

/// The hash of a [`SeriesKey`], which is a hash already.
#[derive(Default)]
struct KeyHasher(u64);

impl Hasher for KeyHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 = self.0.rotate_left(8) ^ u64::from(*byte);
        }
    }

    fn write_u128(&mut self, key: u128) {
        self.0 = key as u64;
    }
}

/// Groups a selector's samples into series one batch at a time, so that a scan can drop each
/// batch once it is folded in instead of holding every batch it read until the end.
pub(super) struct SeriesBuilder<'a, S> {
    matchers: &'a Matchers,
    filter: &'a MetricFilter,
    start_us: i64,
    end_us: i64,
    max_samples: usize,
    // 固定指标名的选择器每行指标名都一样，相邻两行不必再比它。
    names_differ: bool,
    by_key: HashMap<SeriesKey, usize, BuildHasherDefault<KeyHasher>>,
    series: Vec<Keyed<S>>,
    total: usize,
    // The series of the samples taken last and its place: a file keeps each series' rows
    // together, so most samples find their series here.
    last: Option<(SeriesKey, usize)>,
    key_buffer: Vec<u8>,
    // At or before every sample still to be read after the current file (see `read_until`).
    bound: i64,
    // The samples of the run about to be pushed that fall in the window (see `expect_run`).
    expected: usize,
}

impl<'a, S: SeriesSink> SeriesBuilder<'a, S> {
    pub(super) fn new(
        matchers: &'a Matchers,
        filter: &'a MetricFilter,
        start_us: i64,
        end_us: i64,
        max_samples: usize,
    ) -> Self {
        Self {
            matchers,
            filter,
            start_us,
            end_us,
            max_samples,
            names_differ: filter.name().is_none(),
            by_key: HashMap::default(),
            series: Vec::new(),
            total: 0,
            last: None,
            key_buffer: Vec::new(),
            bound: i64::MAX,
            expected: 0,
        }
    }

    /// Says that every sample read after the current file comes at or after `bound`: the first
    /// time of the next file, `i64::MAX` when there is none, and `i64::MIN` for batches whose rows
    /// may come in any order.
    pub(super) fn read_until(&mut self, bound: i64) {
        self.bound = bound;
    }

    /// The place of the series of `key`, added with `labels` when it is new.
    fn place_of(&mut self, key: SeriesKey, labels: impl FnOnce() -> SeriesLabels) -> usize {
        *self.by_key.entry(key).or_insert_with(|| {
            self.series.push(Keyed {
                key,
                labels: labels(),
                sink: S::default(),
            });

            self.total += S::SERIES_COST;
            self.series.len() - 1
        })
    }

    /// Counts `samples` more samples' worth of memory, up to the most the scan may take.
    fn added(&mut self, samples: usize) -> Result<()> {
        self.total += samples;

        if self.total > self.max_samples {
            return Err(Error::invalid(format!(
                "promql selector matched more than {} samples; \
                 narrow the time window or add label matchers",
                self.max_samples
            )));
        }

        Ok(())
    }

    /// Folds one batch into the series and returns how many samples' worth of memory it added.
    pub(super) fn push(&mut self, b: &RecordBatch) -> Result<usize> {
        let (matchers, filter, start_us, end_us, names_differ, bound) = (
            self.matchers,
            self.filter,
            self.start_us,
            self.end_us,
            self.names_differ,
            self.bound,
        );

        let before = self.total;

        let schema = b.schema();

        let (Ok(ts_idx), Ok(value_idx)) = (schema.index_of("_timestamp"), schema.index_of("value"))
        else {
            return Ok(0);
        };

        let ts_arr = b
            .column(ts_idx)
            .as_any()
            .downcast_ref::<TimestampMicrosecondArray>();

        // `value` 列约定是 Float64，但整数值 metric（例如 JSON intake `value: 1` 被
        // 推断成 Int64，或 OTLP 整数 sum/gauge）会落成 Int64/其它数值类型。用 arrow
        // cast 统一转 Float64，避免非 Float64 的 value 列被整批跳过导致图表空白。
        let value_f64 = arrow::compute::cast(b.column(value_idx), &DataType::Float64).ok();

        let (Some(ts_arr), Some(value_f64)) = (ts_arr, value_f64) else {
            return Ok(0);
        };

        let Some(val_arr) = value_f64.as_any().downcast_ref::<Float64Array>() else {
            return Ok(0);
        };

        let temporality_arr = schema
            .index_of(METRIC_TEMPORALITY_FIELD)
            .ok()
            .and_then(|index| b.column(index).as_any().downcast_ref::<StringArray>());

        let monotonic_arr = schema
            .index_of(METRIC_MONOTONIC_FIELD)
            .ok()
            .and_then(|index| b.column(index).as_any().downcast_ref::<BooleanArray>());

        let start_time_i64 = schema
            .index_of(METRIC_START_TIME_UNIX_NANO_FIELD)
            .ok()
            .and_then(|index| arrow::compute::cast(b.column(index), &DataType::Int64).ok());

        let start_time_arr = start_time_i64
            .as_ref()
            .and_then(|array| array.as_any().downcast_ref::<Int64Array>());

        let Some(metric_name_arr) = schema
            .index_of(METRIC_NAME_FIELD)
            .ok()
            .and_then(|index| b.column(index).as_any().downcast_ref::<StringArray>())
        else {
            return Ok(0);
        };

        // label 列一个 batch 解析一次。
        let label_cols = label_columns(b);
        let matcher_cols = MatcherColumns::resolve(matchers, &label_cols);

        // 文件里同一 series 的行连在一起，所以大多数行和上一条被接收的行 label 完全相同。
        // The row before each accepted one, in this batch, so a run of one series builds no key.
        let mut prev_row: Option<usize> = None;

        for row in 0..b.num_rows() {
            if val_arr.is_null(row) || ts_arr.is_null(row) {
                continue;
            }

            let ts = ts_arr.value(row);

            if ts <= start_us || ts > end_us {
                continue;
            }

            if metric_name_arr.is_null(row) || !filter.accepts(metric_name_arr.value(row)) {
                continue;
            }

            if !matcher_cols.matches(&label_cols, row) {
                continue;
            }

            // Most rows repeat the series of the row before, so compare the series columns to it
            // first: equal means the same series as the last accepted row, built and keyed already.
            let place = match (prev_row, self.last) {
                (Some(previous), Some((_, place)))
                    if same_series_columns(
                        previous,
                        row,
                        names_differ,
                        metric_name_arr,
                        &label_cols,
                    ) =>
                {
                    place
                }
                _ => {
                    let name = metric_name_arr.value(row);

                    let labels = label_cols
                        .iter()
                        .filter(|(_, column)| !column.is_null(row))
                        .map(|(label, column)| (*label, column.value(row)));

                    let key = series_key(name, labels.clone(), &mut self.key_buffer);
                    let place = self.place_of(key, || SeriesLabels::built(name, labels));

                    self.last = Some((key, place));
                    place
                }
            };

            prev_row = Some(row);

            let temporality = temporality_arr
                .filter(|array| !array.is_null(row))
                .and_then(|array| (array.value(row) == "delta").then_some(MetricTemporality::Delta))
                .unwrap_or_default();

            let monotonic = monotonic_arr
                .filter(|array| !array.is_null(row))
                .map(|array| array.value(row));

            let start_time_us = start_time_arr
                .filter(|array| !array.is_null(row))
                .map(|array| array.value(row) / 1_000);

            let held = self.series[place].sink.push(
                (ts, val_arr.value(row)),
                MetricSampleMetadata::new(temporality, monotonic, start_time_us),
                bound,
            );

            self.added(held)?;
        }

        Ok(self.total - before)
    }

    /// Closes what one file, or the buffered batches, gave every series; every sample still to be
    /// read comes at or after `bound`. Returns how many samples' worth of memory they gave back, or
    /// `None` when a series can no longer be folded.
    pub(super) fn seal(&mut self, bound: i64) -> Option<usize> {
        self.series.iter_mut().try_fold(0, |released, series| {
            Some(released + series.sink.seal(bound)?)
        })
    }

    /// The series by their labels, each finished, with only the labels `kept` names if it is given.
    pub(super) fn finish(self, kept: Option<&[String]>) -> Vec<(LabelSet, S)> {
        let mut series = self
            .series
            .into_iter()
            .map(
                |Keyed {
                     labels, mut sink, ..
                 }| {
                    sink.finish();
                    (labels.into_set(kept), sink)
                },
            )
            .collect::<Vec<_>>();

        // 稳定排序：series 间按 label 字典序
        series.sort_by(|a, b| a.0.cmp(&b.0));
        series
    }
}

pub(super) fn matcher_matches_value(m: &Matcher, actual: &str) -> bool {
    match &m.op {
        MatchOp::Equal => actual == m.value,
        MatchOp::NotEqual => actual != m.value,
        MatchOp::Re(r) => r.is_match(actual),
        MatchOp::NotRe(r) => !r.is_match(actual),
    }
}
