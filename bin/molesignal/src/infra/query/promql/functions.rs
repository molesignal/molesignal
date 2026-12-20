// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

use super::*;

pub(super) fn sort_instant_vector(mut input: InstantVector, descending: bool) -> InstantVector {
    input.items.sort_by(|a, b| {
        let value_order = if descending {
            b.1.partial_cmp(&a.1)
        } else {
            a.1.partial_cmp(&b.1)
        }
        .unwrap_or(std::cmp::Ordering::Equal);

        value_order.then_with(|| a.0.cmp(&b.0))
    });

    input
}

/// `sort_by_label(v, l, ...)`：按给定 label 值字典序稳定排序（`desc` 取反）。
pub(super) fn sort_instant_vector_by_label(
    mut input: InstantVector,
    labels: &[String],
    descending: bool,
) -> InstantVector {
    input.items.sort_by(|a, b| {
        let mut order = std::cmp::Ordering::Equal;

        for label in labels {
            let av = a.0.get(label).map(String::as_str).unwrap_or("");
            let bv = b.0.get(label).map(String::as_str).unwrap_or("");
            order = av.cmp(bv);

            if order != std::cmp::Ordering::Equal {
                break;
            }
        }

        if descending { order.reverse() } else { order }
    });

    input
}

/// `absent(v)`：`v` 为空 → 返回单条 value=1（labels 取选择器的等值匹配）；否则空。
pub(super) fn absent_vector(expr: &Expr, inner: InstantVector) -> InstantVector {
    if !inner.items.is_empty() {
        return InstantVector::default();
    }

    let labels = match expr {
        Expr::VectorSelector(vs) => absent_labels(&vs.matchers),
        _ => LabelSet::new(),
    };

    InstantVector {
        items: vec![(labels, 1.0)],
    }
}

/// `absent_over_time(v[range])`：窗口内无样本 → value=1；否则空。
pub(super) fn absent_over_time_vector(ms: &MatrixSelector, present: bool) -> InstantVector {
    if present {
        return InstantVector::default();
    }

    InstantVector {
        items: vec![(absent_labels(&ms.vs.matchers), 1.0)],
    }
}

/// 从匹配器里抽出等值（`=`）标签，供 absent 系列填充结果 label 集。
pub(super) fn absent_labels(matchers: &Matchers) -> LabelSet {
    let mut out = LabelSet::new();

    for m in &matchers.matchers {
        if m.name != "__name__" && matches!(m.op, MatchOp::Equal) {
            out.insert(m.name.clone(), m.value.clone());
        }
    }

    out
}

pub(super) fn time_instant_vector(at_us: i64) -> InstantVector {
    vector_from_scalar(at_us as f64 / 1_000_000.0)
}

pub(super) fn vector_from_scalar(value: f64) -> InstantVector {
    InstantVector {
        items: vec![(LabelSet::new(), value)],
    }
}

pub(super) fn scalar_from_vector(input: InstantVector) -> InstantVector {
    let mut items = input.items.into_iter();

    let value = match (items.next(), items.next()) {
        (Some((_, value)), None) => value,
        _ => f64::NAN,
    };

    vector_from_scalar(value)
}

pub(super) fn apply_over_time(
    func: &str,
    quantile: Option<f64>,
    series: Vec<Series>,
) -> InstantVector {
    let items = series
        .into_iter()
        .filter_map(|s| {
            apply_over_time_value(func, quantile, &s.samples).map(|value| (s.labels, value))
        })
        .collect();

    InstantVector { items }
}

pub(super) fn apply_over_time_range(
    func: &str,
    quantile: Option<f64>,
    series: Vec<Series>,
    range: Duration,
    steps: Steps,
) -> RangeVector {
    let range_us = (range.as_micros() as i64).max(1);
    let mut points = Vec::new();

    for s in series {
        let labels = Arc::new(s.labels.clone());

        each_step_window(&s.samples, steps, range_us, |t, _, win| {
            let Some(value) = apply_over_time_value(func, quantile, win) else {
                return;
            };

            points.push(RangePoint {
                ts_us: t,
                labels: labels.clone(),
                value,
            });
        });
    }

    RangeVector { points }
}

pub(super) fn apply_over_time_value(
    func: &str,
    quantile: Option<f64>,
    samples: &[(i64, f64)],
) -> Option<f64> {
    if samples.is_empty() {
        return None;
    }

    let values: Vec<f64> = samples.iter().map(|(_, value)| *value).collect();

    match func {
        "avg_over_time" => Some(values.iter().sum::<f64>() / values.len() as f64),
        "min_over_time" => Some(values.iter().copied().fold(f64::INFINITY, f64::min)),
        "max_over_time" => Some(values.iter().copied().fold(f64::NEG_INFINITY, f64::max)),
        "sum_over_time" => Some(values.iter().sum()),
        "count_over_time" => Some(values.len() as f64),
        "quantile_over_time" => Some(quantile_value(values, quantile?)),
        "stddev_over_time" => Some(stdvar_value(&values).sqrt()),
        "stdvar_over_time" => Some(stdvar_value(&values)),
        "last_over_time" => samples.last().map(|(_, value)| *value),
        "present_over_time" => Some(1.0),
        "mad_over_time" => Some(mad_value(values)),
        _ => None,
    }
}

pub(super) fn quantile_value(mut values: Vec<f64>, q: f64) -> f64 {
    if q.is_nan() {
        return f64::NAN;
    }

    if q < 0.0 {
        return f64::NEG_INFINITY;
    }

    if q > 1.0 {
        return f64::INFINITY;
    }

    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

    if values.len() == 1 {
        return values[0];
    }

    let rank = q * (values.len() - 1) as f64;
    let lower = rank.floor() as usize;
    let upper = rank.ceil() as usize;

    if lower == upper {
        return values[lower];
    }

    let weight = rank - lower as f64;
    values[lower] + (values[upper] - values[lower]) * weight
}

pub(super) fn stdvar_value(values: &[f64]) -> f64 {
    let mean = values.iter().sum::<f64>() / values.len() as f64;

    values
        .iter()
        .map(|value| {
            let delta = value - mean;
            delta * delta
        })
        .sum::<f64>()
        / values.len() as f64
}

pub(super) fn mad_value(values: Vec<f64>) -> f64 {
    let median = quantile_value(values.clone(), 0.5);

    let deviations = values
        .into_iter()
        .map(|value| (value - median).abs())
        .collect();

    quantile_value(deviations, 0.5)
}

/// 裸 instant-vector selector 的 range 求值：每个 step 取 `(t - 5min, t]` 内最新
/// 样本（Prometheus staleness lookback 语义），而不是原样吐出窗口内全部原始样本。
pub(super) fn samples_to_range_vector(series: Vec<Series>, steps: Steps) -> RangeVector {
    let mut points = Vec::new();

    for s in series {
        let labels = Arc::new(s.labels.clone());

        each_step_window(&s.samples, steps, STALENESS_LOOKBACK_US, |t, _, win| {
            let Some(&(_, value)) = win.last() else {
                return;
            };

            points.push(RangePoint {
                ts_us: t,
                labels: labels.clone(),
                value,
            });
        });
    }

    RangeVector { points }
}

/// `histogram_quantile(q, sum by(le)(rate(metric_bucket[5m])))` over classic buckets, the way
/// Prometheus computes it (`bucketQuantile`):
///
/// - each group is the input labels without `le`; buckets with the same `le` are added together;
/// - a group with fewer than two buckets, without a `+Inf` bucket, or with no observations is NaN;
/// - counts are made monotonic, and differences within a relative 1e-12 are treated as float
///   noise rather than as a step;
/// - a rank past the last finite bucket answers that bucket's upper bound, never `+Inf`;
/// - inside a bucket the value is interpolated linearly, from 0 for the first bucket when its
///   upper bound is positive.
pub fn apply_histogram_quantile(q: f64, inner: InstantVector) -> InstantVector {
    let mut grouped: HashMap<LabelSet, Vec<(f64, f64)>> = HashMap::new();

    for (mut labels, value) in inner.items {
        let le = match labels.remove("le") {
            Some(s) => match s.parse::<f64>() {
                Ok(v) => v,
                Err(_) if s == "+Inf" => f64::INFINITY,
                Err(_) => continue,
            },
            None => continue,
        };

        grouped.entry(labels).or_default().push((le, value));
    }

    let items = grouped
        .into_iter()
        .map(|(labels, buckets)| (labels, bucket_quantile(q, buckets)))
        .collect();

    InstantVector { items }
}

/// Relative difference below which two bucket counts are the same count (Prometheus'
/// `smallDeltaTolerance`).
const BUCKET_COUNT_TOLERANCE: f64 = 1e-12;

/// One group's quantile; `buckets` are `(le, cumulative count)` in any order.
fn bucket_quantile(q: f64, mut buckets: Vec<(f64, f64)>) -> f64 {
    if q.is_nan() {
        return f64::NAN;
    }

    if q < 0.0 {
        return f64::NEG_INFINITY;
    }

    if q > 1.0 {
        return f64::INFINITY;
    }

    buckets.sort_by(|a, b| a.0.total_cmp(&b.0));
    buckets.dedup_by(|later, kept| {
        let same = later.0 == kept.0;

        if same {
            kept.1 += later.1;
        }

        same
    });

    let Some(&(last_le, observations)) = buckets.last() else {
        return f64::NAN;
    };

    if last_le != f64::INFINITY || buckets.len() < 2 {
        return f64::NAN;
    }

    ensure_monotonic_counts(&mut buckets);

    if observations == 0.0 || observations.is_nan() {
        return f64::NAN;
    }

    let rank = q * observations;
    let finite = buckets.len() - 1;
    let b = buckets[..finite]
        .iter()
        .position(|&(_, count)| count >= rank)
        .unwrap_or(finite);

    if b == finite {
        return buckets[finite - 1].0;
    }

    if b == 0 && buckets[0].0 <= 0.0 {
        return buckets[0].0;
    }

    let (bucket_end, count) = buckets[b];
    let (bucket_start, below) = if b > 0 { buckets[b - 1] } else { (0.0, 0.0) };

    bucket_start + (bucket_end - bucket_start) * ((rank - below) / (count - below))
}

/// Removes decreases from cumulative counts and folds float noise into the previous count, both
/// without moving the reference count forward.
fn ensure_monotonic_counts(buckets: &mut [(f64, f64)]) {
    let Some(&(_, mut prev)) = buckets.first() else {
        return;
    };

    for bucket in buckets.iter_mut().skip(1) {
        let current = bucket.1;

        if current == prev {
            continue;
        }

        if almost_equal(prev, current, BUCKET_COUNT_TOLERANCE) || current < prev {
            bucket.1 = prev;
            continue;
        }

        prev = current;
    }
}

/// Whether `a` and `b` differ by less than `epsilon` relative to their size (Prometheus'
/// `almost.Equal`).
fn almost_equal(a: f64, b: f64, epsilon: f64) -> bool {
    if a == b {
        return true;
    }

    let abs_sum = a.abs() + b.abs();
    let diff = (a - b).abs();

    if a == 0.0 || b == 0.0 || abs_sum < f64::MIN_POSITIVE {
        return diff < epsilon * f64::MIN_POSITIVE;
    }

    diff / abs_sum.min(f64::MAX) < epsilon
}

/// `histogram_fraction(lower, upper, v)`：classic bucket 直方图中，估算落在
/// `[lower, upper]` 区间内观测值的占比（每个分组返回一个标量，正常区间 ∈ `0..=1`）。
///
/// 与 [`apply_histogram_quantile`] 共用同一套 classic bucket 模型：
/// 1. 按除 `le` 外的标签集分组、组内按 le 升序；
/// 2. 以 `(0, 0)` 为起点、各 `(le, cumulative_count)` 为折点构成分段线性 CDF；
/// 3. `fraction = (rank(upper) - rank(lower)) / total`，`rank(x)` 见 [`histogram_bucket_rank`]。
pub(super) fn apply_histogram_fraction(
    lower: f64,
    upper: f64,
    inner: InstantVector,
) -> InstantVector {
    // group key = labels without "le"（与 apply_histogram_quantile 一致）
    let mut grouped: HashMap<LabelSet, Vec<(f64, f64)>> = HashMap::new();

    for (mut labels, value) in inner.items {
        let le = match labels.remove("le") {
            Some(s) => match s.parse::<f64>() {
                Ok(v) => v,
                Err(_) if s == "+Inf" => f64::INFINITY,
                Err(_) => continue,
            },
            None => continue,
        };

        grouped.entry(labels).or_default().push((le, value));
    }

    let items: Vec<(LabelSet, f64)> = grouped
        .into_iter()
        .filter_map(|(labels, mut buckets)| {
            buckets.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
            let total = buckets.last()?.1;

            if total <= 0.0 {
                return Some((labels, f64::NAN));
            }

            let frac = (histogram_bucket_rank(&buckets, upper)
                - histogram_bucket_rank(&buckets, lower))
                / total;

            Some((labels, frac))
        })
        .collect();

    InstantVector { items }
}

/// classic bucket CDF 在值 `x` 处的累计计数（rank）。`buckets` 已按 le 升序、值为累计计数；
/// 折线起点固定为 `(0, 0)`（与 [`apply_histogram_quantile`] 的插值约定一致）。
///
/// - `x <= 0` → `0`；
/// - 落在某有限桶 `(prev_le, le]` 内 → 在 `(prev_le, prev_cum)`..`(le, cum)` 间线性插值；
/// - `+Inf` 桶不可插值：`x = +Inf` 取全量 `cum`，超出最大有限 le 的有限 `x` 取上一个有限 le 处的累计值。
fn histogram_bucket_rank(buckets: &[(f64, f64)], x: f64) -> f64 {
    if x <= 0.0 {
        return 0.0;
    }

    let mut prev = (0.0f64, 0.0f64);

    for &(le, cum) in buckets {
        if le.is_infinite() {
            return if x.is_infinite() { cum } else { prev.1 };
        }

        if x <= le {
            let span = le - prev.0;

            if span <= 0.0 {
                return cum;
            }

            let frac = (x - prev.0) / span;
            return prev.1 + frac * (cum - prev.1);
        }

        prev = (le, cum);
    }

    prev.1
}

pub(super) fn group_by(
    input: &InstantVector,
    modifier: Option<&LabelModifier>,
) -> Vec<(LabelSet, Vec<f64>)> {
    let mut groups: HashMap<LabelSet, Vec<f64>> = HashMap::new();

    for (ls, v) in &input.items {
        let key = project_labels(ls, modifier);
        groups.entry(key).or_default().push(*v);
    }

    groups.into_iter().collect()
}

pub(super) fn project_labels(ls: &LabelSet, modifier: Option<&LabelModifier>) -> LabelSet {
    match modifier {
        None => LabelSet::new(), // aggregate without modifier → drop all labels
        Some(LabelModifier::Include(labels)) => {
            let mut out = LabelSet::new();

            for k in labels.labels.iter() {
                if let Some(v) = ls.get(k) {
                    out.insert(k.clone(), v.clone());
                }
            }

            out
        }
        // `without` 总是去掉指标名。
        Some(LabelModifier::Exclude(labels)) => {
            let mut out = ls.clone();

            for k in labels.labels.iter() {
                out.remove(k);
            }

            drop_name(&mut out);
            out
        }
    }
}
