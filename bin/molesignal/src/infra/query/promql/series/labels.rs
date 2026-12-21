// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! The labels of a series while it is read. A series found in twenty-four files is met
//! twenty-four times, and its label set is built once, at the end.

use super::*;
use crate::infra::storage::series_index::SeriesIndex;

pub(super) enum SeriesLabels {
    Built(LabelSet),
    /// Those of a series of an index.
    Indexed(Arc<SeriesIndex>, usize),
}

impl SeriesLabels {
    pub(super) fn built<'a>(
        metric: &'a str,
        labels: impl Iterator<Item = (&'a str, &'a str)>,
    ) -> Self {
        Self::Built(label_set(metric, labels))
    }

    /// The labels, `__name__` among them.
    pub(super) fn into_set(self) -> LabelSet {
        match self {
            Self::Built(labels) => labels,
            Self::Indexed(index, series) => label_set(
                index.metric().value(series).unwrap_or_default(),
                index.labels(series),
            ),
        }
    }
}

fn label_set<'a>(metric: &'a str, labels: impl Iterator<Item = (&'a str, &'a str)>) -> LabelSet {
    std::iter::once((METRIC_NAME_LABEL, metric))
        .chain(labels)
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}
