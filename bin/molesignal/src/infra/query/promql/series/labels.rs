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
        Self::Built(
            std::iter::once((METRIC_NAME_LABEL, metric))
                .chain(labels)
                .map(owned)
                .collect(),
        )
    }

    /// The labels, `__name__` among them: all, or those `kept` names.
    pub(super) fn into_set(self, kept: Option<&[String]>) -> LabelSet {
        let is_kept = |name: &str| kept.is_none_or(|kept| kept.iter().any(|label| label == name));

        match self {
            Self::Built(mut labels) => {
                if kept.is_some() {
                    labels.retain(|name, _| is_kept(name));
                }

                labels
            }
            Self::Indexed(index, series) => {
                let metric = index.metric().value(series).unwrap_or_default();

                std::iter::once((METRIC_NAME_LABEL, metric))
                    .chain(index.labels(series))
                    .filter(|(name, _)| is_kept(name))
                    .map(owned)
                    .collect()
            }
        }
    }
}

fn owned((name, value): (&str, &str)) -> (String, String) {
    (name.to_string(), value.to_string())
}
