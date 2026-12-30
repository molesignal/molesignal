// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! `sum`, `avg`, `min`, `max`, `count` and `group` of a range vector, added up at each step group
//! by group as the values come instead of gathered into a list per step and group first. The
//! values of a step are added in the order they come, as [`apply_regular_aggregate`] adds them,
//! so the answer is the same to the bit.

use super::*;

/// The aggregations whose value at a step is folded from the values one at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::infra::query::promql) enum StepFold {
    Sum,
    Avg,
    Min,
    Max,
    Count,
    Group,
}

impl StepFold {
    pub(in crate::infra::query::promql) fn of(op: &str) -> Option<Self> {
        Some(match op {
            "sum" => Self::Sum,
            "avg" => Self::Avg,
            "min" => Self::Min,
            "max" => Self::Max,
            "count" => Self::Count,
            "group" => Self::Group,
            _ => return None,
        })
    }
}

/// What a group holds at one step: the values folded so far and how many; none yet when 0.
#[derive(Debug, Clone, Copy, Default)]
struct Cell {
    folded: f64,
    values: u32,
}

/// The groups of an aggregation over the steps of a range query.
pub(in crate::infra::query::promql) struct StepGroups<'m> {
    fold: StepFold,
    modifier: Option<&'m LabelModifier>,
    steps: Steps,
    /// The labels of each group, in the order first met, with a cell per step.
    groups: Vec<(LabelSet, Vec<Cell>)>,
    group_of: HashMap<LabelSet, usize>,
}

impl<'m> StepGroups<'m> {
    pub(in crate::infra::query::promql) fn new(
        fold: StepFold,
        modifier: Option<&'m LabelModifier>,
        steps: Steps,
    ) -> Self {
        Self {
            fold,
            modifier,
            steps,
            groups: Vec::new(),
            group_of: HashMap::new(),
        }
    }

    /// The group of the values of a series with `labels`.
    pub(in crate::infra::query::promql) fn group(&mut self, labels: &LabelSet) -> usize {
        let labels = project_labels(labels, self.modifier);

        if let Some(&group) = self.group_of.get(&labels) {
            return group;
        }

        let cells = (self.steps.end_us - self.steps.start_us) / self.steps.step_us.max(1) + 1;

        self.groups
            .push((labels.clone(), vec![Cell::default(); cells as usize]));

        self.group_of.insert(labels, self.groups.len() - 1);
        self.groups.len() - 1
    }

    /// Folds the value of a series of `group` at step `ts_us`.
    pub(in crate::infra::query::promql) fn add(&mut self, group: usize, ts_us: i64, value: f64) {
        let step = self.steps.place(ts_us);
        let cell = &mut self.groups[group].1[step];

        fold_cell(cell, self.fold, value);
    }

    /// Folds the values of a series of `group`, each at the place of its step among the steps
    /// ([`Steps::place`]), as [`add`](Self::add) folds them one at a time.
    pub(in crate::infra::query::promql) fn add_steps(
        &mut self,
        group: usize,
        points: &[(u32, f64)],
    ) {
        let cells = &mut self.groups[group].1;

        // One loop for each fold, so that none asks which fold it is at every value.
        match self.fold {
            StepFold::Sum => fold_each(cells, points, StepFold::Sum),
            StepFold::Avg => fold_each(cells, points, StepFold::Avg),
            StepFold::Min => fold_each(cells, points, StepFold::Min),
            StepFold::Max => fold_each(cells, points, StepFold::Max),
            StepFold::Count => fold_each(cells, points, StepFold::Count),
            StepFold::Group => fold_each(cells, points, StepFold::Group),
        }
    }

    /// Folds every point of `vector`, a series' points one after another.
    pub(in crate::infra::query::promql) fn add_vector(&mut self, vector: &RangeVector) {
        for series in vector
            .points
            .chunk_by(|a, b| Arc::ptr_eq(&a.labels, &b.labels))
        {
            let group = self.group(&series[0].labels);

            for point in series {
                self.add(group, point.ts_us, point.value);
            }
        }
    }

    /// The aggregation of every group at every step it has a value, group by group in the order
    /// first met, each in order of time.
    pub(in crate::infra::query::promql) fn into_range_vector(self) -> RangeVector {
        let mut points = Vec::new();

        for (labels, cells) in self.groups {
            let labels = Arc::new(labels);

            for (step, cell) in cells.iter().enumerate() {
                if cell.values == 0 {
                    continue;
                }

                let value = match self.fold {
                    StepFold::Sum | StepFold::Min | StepFold::Max => cell.folded,
                    StepFold::Avg => cell.folded / cell.values as f64,
                    StepFold::Count => cell.values as f64,
                    StepFold::Group => 1.0,
                };

                points.push(RangePoint {
                    ts_us: self.steps.start_us + step as i64 * self.steps.step_us.max(1),
                    labels: labels.clone(),
                    value,
                });
            }
        }

        RangeVector { points }
    }
}

/// Folds `value` into what `cell` holds.
#[inline(always)]
fn fold_cell(cell: &mut Cell, fold: StepFold, value: f64) {
    cell.folded = match (cell.values, fold) {
        // As `Iterator::sum` starts, whatever value it starts from.
        (0, StepFold::Sum | StepFold::Avg) => std::iter::once(value).sum(),
        (0, StepFold::Min) => f64::INFINITY.min(value),
        (0, StepFold::Max) => f64::NEG_INFINITY.max(value),
        (_, StepFold::Sum | StepFold::Avg) => cell.folded + value,
        (_, StepFold::Min) => cell.folded.min(value),
        (_, StepFold::Max) => cell.folded.max(value),
        (_, StepFold::Count | StepFold::Group) => 0.0,
    };

    cell.values += 1;
}

/// Folds every value of `points` into the cell of its step, with `fold` known where it is
/// inlined.
#[inline(always)]
fn fold_each(cells: &mut [Cell], points: &[(u32, f64)], fold: StepFold) {
    for &(step, value) in points {
        fold_cell(&mut cells[step as usize], fold, value);
    }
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

    /// Every fold gives what grouping the points and aggregating each group's values gives, to
    /// the bit and in the same order, with series that miss steps and come back later.
    #[test]
    fn folding_gives_what_grouping_gives() {
        let (a, b, c) = (
            labels(&[("host", "a"), ("zone", "x")]),
            labels(&[("host", "b"), ("zone", "x")]),
            labels(&[("host", "c"), ("zone", "y")]),
        );

        let points = [
            (&a, 0, 0.1),
            (&a, 20, 0.2),
            (&c, 10, -0.0),
            (&b, 0, 0.7),
            (&b, 10, f64::NAN),
            (&b, 20, 1e300),
            (&a, 30, 3.5),
            (&b, 0, -2.25),
        ]
        .map(|(labels, ts_us, value)| RangePoint {
            ts_us,
            labels: labels.clone(),
            value,
        });

        let vector = RangeVector {
            points: points.to_vec(),
        };

        let Expr::Aggregate(agg) = parser::parse("sum by (zone) (m)").unwrap() else {
            panic!("not an aggregation");
        };

        let steps = Steps::new(0, 30, 10);

        for op in ["sum", "avg", "min", "max", "count", "group"] {
            let mut groups =
                StepGroups::new(StepFold::of(op).unwrap(), agg.modifier.as_ref(), steps);
            groups.add_vector(&vector);

            let folded = groups
                .into_range_vector()
                .points
                .into_iter()
                .map(|point| {
                    (
                        point.ts_us,
                        point.labels.as_ref().clone(),
                        point.value.to_bits(),
                    )
                })
                .collect::<Vec<_>>();

            let grouped = group_range_points(&vector.points, agg.modifier.as_ref())
                .into_iter()
                .flat_map(|((ts_us, labels), values)| {
                    apply_regular_aggregate(op, labels, values, None)
                        .unwrap()
                        .into_iter()
                        .map(move |(labels, value)| (ts_us, labels, value.to_bits()))
                })
                .collect::<Vec<_>>();

            assert_eq!(folded, grouped, "{op}");

            // A series' values folded at their steps' places fold as one at a time.
            let mut by_steps =
                StepGroups::new(StepFold::of(op).unwrap(), agg.modifier.as_ref(), steps);

            for series in vector
                .points
                .chunk_by(|a, b| Arc::ptr_eq(&a.labels, &b.labels))
            {
                let group = by_steps.group(&series[0].labels);

                let points = series
                    .iter()
                    .map(|point| (steps.place(point.ts_us) as u32, point.value))
                    .collect::<Vec<_>>();

                by_steps.add_steps(group, &points);
            }

            let stepped = by_steps
                .into_range_vector()
                .points
                .into_iter()
                .map(|point| {
                    (
                        point.ts_us,
                        point.labels.as_ref().clone(),
                        point.value.to_bits(),
                    )
                })
                .collect::<Vec<_>>();

            assert_eq!(stepped, folded, "{op} by steps");
        }
    }
}
