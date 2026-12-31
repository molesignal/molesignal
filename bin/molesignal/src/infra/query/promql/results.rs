// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

use std::collections::BTreeSet;

use super::*;

/// 把 instant 结果转为 [`QueryResult`] —— 列布局 `[ts, value, ...labels]`。
pub(super) fn instant_to_query_result(v: InstantVector, started: Instant) -> QueryResult {
    let mut all_labels: BTreeMap<String, ()> = BTreeMap::new();

    for (ls, _) in &v.items {
        for k in ls.keys() {
            all_labels.insert(k.clone(), ());
        }
    }

    let mut columns = vec!["value".to_string()];
    columns.extend(all_labels.keys().cloned());

    let rows: Vec<Vec<serde_json::Value>> = v
        .items
        .into_iter()
        .map(|(ls, val)| {
            let mut row = vec![serde_json::json!(val)];

            for k in all_labels.keys() {
                row.push(
                    ls.get(k)
                        .map(|s| serde_json::Value::String(s.clone()))
                        .unwrap_or(serde_json::Value::Null),
                );
            }

            row
        })
        .collect();

    let scanned = rows.len() as u64;

    QueryResult {
        columns,
        rows,
        scanned_rows: scanned,
        duration: started.elapsed().as_micros() as u64,
        federation: None,
    }
}

/// 在全局行数上限内为每条 series 公平分配点数，并在每条 series 内均匀取样。
///
/// 相比直接保留最后 N 行，这会尽量保留每条 series 的首尾时间点和完整时间跨度。
/// 当 series 数本身超过上限时，只能按 label 稳定顺序保留前 N 条 series 的最新点。
fn limit_range_points(points: Vec<RangePoint>, limit: Option<usize>) -> Vec<RangePoint> {
    let Some(limit) = limit.filter(|limit| *limit > 0) else {
        return points;
    };

    if points.len() <= limit {
        return points;
    }

    let mut grouped: BTreeMap<Arc<LabelSet>, Vec<RangePoint>> = BTreeMap::new();

    for point in points {
        grouped.entry(point.labels.clone()).or_default().push(point);
    }

    let mut series = grouped.into_values().collect::<Vec<_>>();

    for points in &mut series {
        points.sort_by_key(|point| point.ts_us);
    }

    let series_count = series.len();
    let base = limit / series_count;
    let remainder = limit % series_count;

    let mut budgets = series
        .iter()
        .enumerate()
        .map(|(index, points)| (base + usize::from(index < remainder)).min(points.len()))
        .collect::<Vec<_>>();

    // Short series may not consume their equal share. Redistribute that
    // capacity deterministically among series that still have points.
    let mut unused = limit.saturating_sub(budgets.iter().sum());

    while unused > 0 {
        let active = budgets
            .iter()
            .enumerate()
            .filter_map(|(index, budget)| (*budget < series[index].len()).then_some(index))
            .collect::<Vec<_>>();

        if active.is_empty() {
            break;
        }

        let share = (unused / active.len()).max(1);

        for index in active {
            let added = share.min(series[index].len() - budgets[index]).min(unused);
            budgets[index] += added;
            unused -= added;

            if unused == 0 {
                break;
            }
        }
    }

    let mut limited = Vec::with_capacity(limit);

    for (points, budget) in series.into_iter().zip(budgets) {
        match budget {
            0 => {}
            1 => {
                if let Some(point) = points.into_iter().next_back() {
                    limited.push(point);
                }
            }
            budget if budget >= points.len() => limited.extend(points),
            budget => {
                let last = points.len() - 1;
                let mut points = points.into_iter().map(Some).collect::<Vec<_>>();

                for slot in 0..budget {
                    let index = slot * last / (budget - 1);

                    if let Some(point) = points[index].take() {
                        limited.push(point);
                    }
                }
            }
        }
    }

    limited
}

/// A range result as a [`QueryResult`] of columns `[_timestamp, value, ...labels]`, in order of
/// time, and of labels at one time.
pub(super) fn range_to_query_result(
    v: RangeVector,
    started: Instant,
    limit: Option<usize>,
) -> QueryResult {
    let points = limit_range_points(v.points, limit);
    let sets = LabelSets::of(&points);

    // A point's place in label order stands in for its labels, and its place in the result for
    // the order a stable sort keeps of equal ones.
    let mut order = points
        .iter()
        .enumerate()
        .map(|(at, point)| (point.ts_us, sets.rank[sets.place[at]], at))
        .collect::<Vec<_>>();

    order.sort_unstable();

    let names = sets
        .sets
        .iter()
        .flat_map(|labels| labels.keys().map(String::as_str))
        .collect::<BTreeSet<_>>();

    let cells = sets
        .sets
        .iter()
        .map(|labels| {
            names
                .iter()
                .map(|name| {
                    labels.get(*name).map_or(serde_json::Value::Null, |value| {
                        serde_json::Value::String(value.clone())
                    })
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();

    let mut columns = vec!["_timestamp".to_string(), "value".to_string()];
    columns.extend(names.iter().map(|name| name.to_string()));

    let rows = order
        .into_iter()
        .map(|(ts_us, _, at)| {
            let mut row = Vec::with_capacity(2 + names.len());
            row.push(serde_json::json!(ts_us));
            row.push(serde_json::json!(points[at].value));
            row.extend(cells[sets.place[at]].iter().cloned());
            row
        })
        .collect::<Vec<Vec<serde_json::Value>>>();

    let scanned = rows.len() as u64;

    QueryResult {
        columns,
        rows,
        scanned_rows: scanned,
        duration: started.elapsed().as_micros() as u64,
        federation: None,
    }
}

/// The label sets of a range result, each once however many of its points share it.
struct LabelSets {
    sets: Vec<Arc<LabelSet>>,
    /// The set of each point.
    place: Vec<usize>,
    /// Each set's place in label order, the same for sets of equal labels.
    rank: Vec<u32>,
}

impl LabelSets {
    fn of(points: &[RangePoint]) -> Self {
        let mut sets = Vec::new();
        let mut set_of = HashMap::new();

        // The points of a series share its labels, so one set is told from another by its place
        // in memory before any label is compared.
        let place = points
            .iter()
            .map(|point| {
                *set_of.entry(Arc::as_ptr(&point.labels)).or_insert_with(|| {
                    sets.push(point.labels.clone());
                    sets.len() - 1
                })
            })
            .collect();

        let mut sorted = (0..sets.len()).collect::<Vec<_>>();
        sorted.sort_unstable_by(|&a, &b| sets[a].cmp(&sets[b]));

        let mut rank = vec![0; sets.len()];
        let mut next = 0;

        for (at, &set) in sorted.iter().enumerate() {
            if at > 0 && sets[sorted[at - 1]] != sets[set] {
                next += 1;
            }

            rank[set] = next;
        }

        Self { sets, place, rank }
    }
}
