// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Grouping a range vector for an aggregation.

use super::*;

/// The values of one group at one step.
struct Step {
    ts_us: i64,
    values: Vec<f64>,
}

/// One group's steps, in order of time.
struct Group {
    labels: LabelSet,
    steps: Vec<Step>,
}

impl Group {
    /// Adds the points of one series. They come in order of time, at mostly the steps the group
    /// has already, so each is found beside the one before.
    fn add(&mut self, points: &[RangePoint]) {
        let known = self.steps.len();
        let mut at = 0;
        let mut before = i64::MIN;

        for point in points {
            if point.ts_us <= before {
                at = 0;
            }

            before = point.ts_us;

            if self.steps[at..known]
                .first()
                .is_some_and(|step| step.ts_us != point.ts_us)
            {
                at += self.steps[at..known].partition_point(|step| step.ts_us < point.ts_us);
            }

            match self.steps[at..known].first_mut() {
                Some(step) if step.ts_us == point.ts_us => {
                    step.values.push(point.value);
                    at += 1;
                }
                _ => self.steps.push(Step {
                    ts_us: point.ts_us,
                    values: vec![point.value],
                }),
            }
        }

        // The steps new to the group follow those it had, unless this series starts earlier.
        let joined = &self.steps[known.saturating_sub(1)..];

        if !joined.is_sorted_by(|a, b| a.ts_us < b.ts_us) {
            self.steps.sort_by_key(|step| step.ts_us);

            self.steps.dedup_by(|later, kept| {
                let same = later.ts_us == kept.ts_us;

                if same {
                    kept.values.append(&mut later.values);
                }

                same
            });
        }
    }
}

/// The values of a range vector by step and by their labels as `modifier` keeps them. A series'
/// points share one label set and come one after another, so each series is projected and finds
/// its group once instead of once a point: a day of a few thousand series is millions of points.
pub(in crate::infra::query::promql) fn group_range_points(
    points: &[RangePoint],
    modifier: Option<&LabelModifier>,
) -> Vec<((i64, LabelSet), Vec<f64>)> {
    let mut groups: Vec<Group> = Vec::new();
    let mut group_of: HashMap<LabelSet, usize> = HashMap::new();

    for series in points.chunk_by(|a, b| Arc::ptr_eq(&a.labels, &b.labels)) {
        let labels = project_labels(&series[0].labels, modifier);

        let group = match group_of.get(&labels) {
            Some(&group) => group,
            None => {
                groups.push(Group {
                    labels: labels.clone(),
                    steps: Vec::new(),
                });

                group_of.insert(labels, groups.len() - 1);
                groups.len() - 1
            }
        };

        groups[group].add(series);
    }

    groups
        .into_iter()
        .flat_map(|Group { labels, steps }| {
            steps
                .into_iter()
                .map(move |step| ((step.ts_us, labels.clone()), step.values))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(pairs: &[(&str, &str)]) -> Arc<LabelSet> {
        Arc::new(
            pairs
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
        )
    }

    fn series(labels: &Arc<LabelSet>, steps: &[(i64, f64)]) -> Vec<RangePoint> {
        steps
            .iter()
            .map(|(ts_us, value)| RangePoint {
                ts_us: *ts_us,
                labels: labels.clone(),
                value: *value,
            })
            .collect()
    }

    /// Series of a group that start earlier, end later, miss steps or give their points one by
    /// one land on the same steps.
    #[test]
    fn a_group_has_each_step_once_in_order() {
        let (a, b, c) = (
            labels(&[("host", "a"), ("zone", "x")]),
            labels(&[("host", "b"), ("zone", "x")]),
            labels(&[("host", "c"), ("zone", "y")]),
        );

        let points = [
            series(&a, &[(20, 1.0), (30, 2.0), (50, 3.0)]),
            series(&c, &[(30, 9.0)]),
            series(&b, &[(10, 4.0), (30, 5.0), (40, 6.0), (60, 7.0)]),
            series(&a, &[(60, 8.0)]),
            series(&b, &[(20, 0.5), (20, 0.25)]),
        ]
        .concat();

        let Expr::Aggregate(agg) = parser::parse("sum by (zone) (m)").unwrap() else {
            panic!("not an aggregation");
        };

        let grouped = group_range_points(&points, agg.modifier.as_ref())
            .into_iter()
            .map(|((ts_us, labels), values)| (labels["zone"].clone(), ts_us, values))
            .collect::<Vec<_>>();

        let expected = [
            ("x", 10, vec![4.0]),
            ("x", 20, vec![1.0, 0.5, 0.25]),
            ("x", 30, vec![2.0, 5.0]),
            ("x", 40, vec![6.0]),
            ("x", 50, vec![3.0]),
            ("x", 60, vec![7.0, 8.0]),
            ("y", 30, vec![9.0]),
        ]
        .map(|(zone, ts_us, values)| (zone.to_string(), ts_us, values));

        assert_eq!(grouped, expected);
    }
}
