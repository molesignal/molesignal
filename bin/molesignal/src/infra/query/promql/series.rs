// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

use arrow::{
    array::{BooleanArray, Int64Array},
    datatypes::Field,
};
use domain::metrics::{
    METRIC_MONOTONIC_FIELD, METRIC_NAME_FIELD, METRIC_START_TIME_UNIX_NANO_FIELD,
    METRIC_TEMPORALITY_FIELD, is_metric_identity_storage_field,
};

use super::*;

mod merge;

/// 把 record batches 按 (指标名 + matchers 过滤) + (labels 分组) 转 Vec<Series>。
///
/// 热路径：每行只做「时间裁剪 → 指标名与 matcher 直读列值 → series key 查表」三件事，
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

    Ok(into_series(builder.finish()))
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

    /// Closes what one file, or the buffered batches, gave the series; `bound` is as for `push`.
    /// Returns how many samples' worth of memory it gave back, or `None` when the series can no
    /// longer be folded: a sample came before what was folded.
    fn seal(&mut self, _bound: i64) -> Option<usize> {
        Some(0)
    }

    /// Called once the scan has read everything.
    fn finish(&mut self) {}

    /// Whether a file can be folded on its own and then joined to what came before it
    /// ([`then`](Self::then)), so that files are folded in parallel.
    const MERGES: bool = false;

    /// Joins `later`, what files whose samples all come after this one's gave the series, each
    /// sealed. False when the series can no longer be folded.
    fn then(&mut self, _later: Self) -> bool {
        false
    }
}

impl SeriesSink for Series {
    const MATERIALIZES: bool = true;
    const SERIES_COST: usize = 0;

    fn push(&mut self, sample: (i64, f64), metadata: MetricSampleMetadata, _bound: i64) -> usize {
        self.push_sample(sample, metadata);
        1
    }

    /// Sorts the samples by time, keeping the value read last for a repeated timestamp.
    fn finish(&mut self) {
        if !self.sample_metadata.is_empty() {
            debug_assert_eq!(self.samples.len(), self.sample_metadata.len());

            let mut combined = self
                .samples
                .drain(..)
                .zip(self.sample_metadata.drain(..))
                .collect::<Vec<_>>();

            combined.sort_by_key(|(sample, _)| sample.0);
            let mut deduplicated: Vec<((i64, f64), MetricSampleMetadata)> =
                Vec::with_capacity(combined.len());

            for point in combined {
                if let Some(last) = deduplicated.last_mut()
                    && last.0.0 == point.0.0
                {
                    *last = point;
                    continue;
                }

                deduplicated.push(point);
            }

            (self.samples, self.sample_metadata) = deduplicated.into_iter().unzip();
            return;
        }

        self.samples.sort_by_key(|&(t, _)| t);
        // Multiple batches can contain the same series/timestamp (for example
        // retrying an intake). Keep the most recently materialized value so a
        // duplicate point cannot create a zero-duration or artificial reset.
        let mut deduplicated: Vec<(i64, f64)> = Vec::with_capacity(self.samples.len());

        for sample in self.samples.drain(..) {
            if let Some(last) = deduplicated.last_mut()
                && last.0 == sample.0
            {
                *last = sample;
                continue;
            }

            deduplicated.push(sample);
        }

        self.samples = deduplicated;
    }
}

/// The series a materializing scan finished, with their labels.
pub(super) fn into_series(scanned: Vec<(LabelSet, Series)>) -> Vec<Series> {
    scanned
        .into_iter()
        .map(|(labels, series)| Series { labels, ..series })
        .collect()
}

/// Groups a selector's samples into series one batch at a time, so that a scan can drop each
/// batch once it is folded in instead of holding every batch it read until the end.
pub(super) struct SeriesBuilder<'a, S> {
    matchers: &'a Matchers,
    filter: &'a MetricFilter,
    start_us: i64,
    end_us: i64,
    max_samples: usize,
    // 固定指标名的选择器每行指标名都一样，series key 里不必再放它。
    key_has_name: bool,
    by_key: HashMap<String, usize>,
    series: Vec<(LabelSet, S)>,
    total: usize,
    key_buf: String,
    // The series of the row before: a file keeps each series' rows together, so most rows find
    // their series here without hashing the key.
    last_key: String,
    last_index: Option<usize>,
    // At or before every sample still to be read after the current file (see `read_until`).
    bound: i64,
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
            key_has_name: filter.name().is_none(),
            by_key: HashMap::new(),
            series: Vec::new(),
            total: 0,
            key_buf: String::new(),
            last_key: String::new(),
            last_index: None,
            bound: i64::MAX,
        }
    }

    /// Says that every sample read after the current file comes at or after `bound`: the first
    /// time of the next file, `i64::MAX` when there is none, and `i64::MIN` for batches whose rows
    /// may come in any order.
    pub(super) fn read_until(&mut self, bound: i64) {
        self.bound = bound;
    }

    /// Folds one batch into the series and returns how many samples' worth of memory it added.
    pub(super) fn push(&mut self, b: &RecordBatch) -> Result<usize> {
        let (matchers, filter, start_us, end_us, max_samples, key_has_name, bound) = (
            self.matchers,
            self.filter,
            self.start_us,
            self.end_us,
            self.max_samples,
            self.key_has_name,
            self.bound,
        );

        let Self {
            by_key,
            series,
            total,
            key_buf,
            last_key,
            last_index,
            ..
        } = self;

        let before = *total;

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
            let idx = if let (Some(previous), Some(index)) = (prev_row, *last_index)
                && same_series_columns(previous, row, key_has_name, metric_name_arr, &label_cols)
            {
                index
            } else {
                key_buf.clear();

                if key_has_name {
                    key_buf.push_str(metric_name_arr.value(row));
                    key_buf.push('\u{2}');
                }

                for (name, arr) in &label_cols {
                    if arr.is_null(row) {
                        continue;
                    }

                    key_buf.push_str(name);
                    key_buf.push('\u{1}');
                    key_buf.push_str(arr.value(row));
                    key_buf.push('\u{2}');
                }

                match *last_index {
                    Some(i) if *last_key == *key_buf => i,
                    _ => {
                        let idx = match by_key.get(key_buf.as_str()) {
                            Some(&i) => i,
                            None => {
                                let mut labels = LabelSet::new();

                                labels.insert(
                                    METRIC_NAME_LABEL.into(),
                                    metric_name_arr.value(row).to_string(),
                                );

                                for (name, arr) in &label_cols {
                                    if !arr.is_null(row) {
                                        labels.insert(
                                            (*name).to_string(),
                                            arr.value(row).to_string(),
                                        );
                                    }
                                }

                                series.push((labels, S::default()));
                                *total += S::SERIES_COST;
                                by_key.insert(key_buf.clone(), series.len() - 1);
                                series.len() - 1
                            }
                        };

                        last_key.clone_from(key_buf);
                        *last_index = Some(idx);
                        idx
                    }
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

            *total += series[idx].1.push(
                (ts, val_arr.value(row)),
                MetricSampleMetadata::new(temporality, monotonic, start_time_us),
                bound,
            );

            if *total > max_samples {
                return Err(Error::invalid(format!(
                    "promql selector matched more than {max_samples} samples; \
                     narrow the time window or add label matchers"
                )));
            }
        }

        Ok(*total - before)
    }

    /// Closes what one file, or the buffered batches, gave every series; every sample still to be
    /// read comes at or after `bound`. Returns how many samples' worth of memory they gave back, or
    /// `None` when a series can no longer be folded.
    pub(super) fn seal(&mut self, bound: i64) -> Option<usize> {
        self.series
            .iter_mut()
            .try_fold(0, |released, (_, sink)| Some(released + sink.seal(bound)?))
    }

    /// The series by their labels, each finished.
    pub(super) fn finish(mut self) -> Vec<(LabelSet, S)> {
        for (_, sink) in &mut self.series {
            sink.finish();
        }

        // 稳定排序：series 间按 label 字典序
        self.series.sort_by(|a, b| a.0.cmp(&b.0));
        self.series
    }
}

/// matchers 与 label 列的预解析绑定：每个 matcher 解析一次列下标（缺列＝label
/// 视为空串），行循环里直接读列值判断，避免先构建 LabelSet 再匹配。
struct MatcherColumns<'m> {
    plain: Vec<(Option<usize>, &'m Matcher)>,
    or_groups: Vec<Vec<(Option<usize>, &'m Matcher)>>,
}

impl<'m> MatcherColumns<'m> {
    fn resolve(matchers: &'m Matchers, label_cols: &[(&str, &StringArray)]) -> Self {
        let col_of = |m: &Matcher| label_cols.iter().position(|(name, _)| *name == m.name);

        Self {
            plain: matchers.matchers.iter().map(|m| (col_of(m), m)).collect(),
            or_groups: matchers
                .or_matchers
                .iter()
                .map(|g| g.iter().map(|m| (col_of(m), m)).collect())
                .collect(),
        }
    }

    /// PromQL 选择器匹配语义：plain matchers 全部命中，且（若有 or 组）任一
    /// or 组整组命中。直接读列值，不构建 LabelSet。
    fn matches(&self, label_cols: &[(&str, &StringArray)], row: usize) -> bool {
        for (col, m) in &self.plain {
            if !match_row(*col, m, label_cols, row) {
                return false;
            }
        }

        for group in &self.or_groups {
            if group
                .iter()
                .all(|(col, m)| match_row(*col, m, label_cols, row))
            {
                return true;
            }
        }

        self.or_groups.is_empty() || !self.plain.is_empty()
    }
}

fn match_row(
    col: Option<usize>,
    m: &Matcher,
    label_cols: &[(&str, &StringArray)],
    row: usize,
) -> bool {
    if m.name == "__name__" {
        return true;
    }

    let actual = col
        .map(|i| {
            let arr = label_cols[i].1;
            if arr.is_null(row) { "" } else { arr.value(row) }
        })
        .unwrap_or("");

    matcher_matches_value(m, actual)
}

pub(super) fn matcher_matches_value(m: &Matcher, actual: &str) -> bool {
    match &m.op {
        MatchOp::Equal => actual == m.value,
        MatchOp::NotEqual => actual != m.value,
        MatchOp::Re(r) => r.is_match(actual),
        MatchOp::NotRe(r) => !r.is_match(actual),
    }
}

/// Whether two rows carry the same series: the same metric name (when the key keeps it) and, for
/// every label column, both absent or both the same value — exactly what the series key compares,
/// column by column instead of built into a string. Both rows have passed the metric and matcher
/// tests, so their metric name is present.
fn same_series_columns(
    previous: usize,
    row: usize,
    key_has_name: bool,
    metric_name_arr: &StringArray,
    label_cols: &[(&str, &StringArray)],
) -> bool {
    if key_has_name && metric_name_arr.value(previous) != metric_name_arr.value(row) {
        return false;
    }

    label_cols.iter().all(|(_, arr)| {
        let (previous_null, row_null) = (arr.is_null(previous), arr.is_null(row));
        previous_null == row_null && (previous_null || arr.value(previous) == arr.value(row))
    })
}

/// 一个 batch 里当作 label 的列，按列名排序：series key 不受 schema 演进带来的列序差异影响。
fn label_columns(batch: &RecordBatch) -> Vec<(&str, &StringArray)> {
    let mut columns = batch
        .schema_ref()
        .fields()
        .iter()
        .zip(batch.columns())
        .filter(|(field, _)| is_label_column(field))
        .filter_map(|(field, column)| {
            column
                .as_any()
                .downcast_ref::<StringArray>()
                .map(|array| (field.name().as_str(), array))
        })
        .collect::<Vec<_>>();

    columns.sort_by_key(|(name, _)| *name);
    columns
}

/// 当作 label 的列：`_timestamp`、`value` 与存储身份列以外的 Utf8 列。
fn is_label_column(field: &Field) -> bool {
    let name = field.name().as_str();

    name != "_timestamp"
        && name != "value"
        && !is_metric_identity_storage_field(name)
        && matches!(field.data_type(), DataType::Utf8)
}
