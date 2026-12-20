// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! The label columns of a batch of samples, as text or as dictionaries, and what a scan asks of
//! them row by row: whether a row passes the matchers, and whether it carries the series of the
//! row before.

use arrow::{
    array::{Array, ArrayRef, AsArray, DictionaryArray, Int32Array, StringArray},
    datatypes::{DataType, Field, Int32Type},
};
use domain::metrics::is_metric_identity_storage_field;

use super::*;

/// One label column of a batch: text, or keys over a dictionary of values (see
/// [`ReadOptions::with_dictionary`](crate::infra::storage::parquet::reader::ReadOptions::with_dictionary)).
#[derive(Clone)]
pub(super) enum LabelColumn<'a> {
    Text(&'a StringArray),
    /// The keys, and the dictionary's values as text. A data file stores text as plain bytes, so
    /// a dictionary read from it holds bytes; they are taken as text once per batch, a handful of
    /// distinct values, not once per row.
    Dictionary(&'a Int32Array, StringArray),
}

impl<'a> LabelColumn<'a> {
    fn of(column: &'a ArrayRef) -> Option<Self> {
        if let Some(text) = column.as_any().downcast_ref::<StringArray>() {
            return Some(Self::Text(text));
        }

        let dictionary = column
            .as_any()
            .downcast_ref::<DictionaryArray<Int32Type>>()?;

        let values = dictionary.values();

        let text = match values.data_type() {
            DataType::Utf8 => values.as_string::<i32>().clone(),
            DataType::Binary => {
                let bytes = values.as_binary::<i32>();

                // Intake checked the text it stored; bytes that are not text still read, lossily,
                // rather than drop the label.
                StringArray::try_from_binary(bytes.clone()).unwrap_or_else(|_| {
                    bytes
                        .iter()
                        .map(|value| value.map(String::from_utf8_lossy))
                        .collect()
                })
            }
            _ => return None,
        };

        Some(Self::Dictionary(dictionary.keys(), text))
    }

    pub(super) fn is_null(&self, row: usize) -> bool {
        match self {
            Self::Text(text) => text.is_null(row),
            Self::Dictionary(keys, _) => keys.is_null(row),
        }
    }

    /// The row's value; call only where it is not null.
    pub(super) fn value(&self, row: usize) -> &str {
        match self {
            Self::Text(text) => text.value(row),
            Self::Dictionary(keys, values) => values.value(keys.value(row) as usize),
        }
    }

    /// Whether two rows are both absent or hold the same value. Equal keys hold the same value;
    /// a dictionary may still hold a value twice, so other keys compare their values.
    fn same(&self, a: usize, b: usize) -> bool {
        let (a_null, b_null) = (self.is_null(a), self.is_null(b));

        if a_null || b_null {
            return a_null == b_null;
        }

        match self {
            Self::Text(text) => text.value(a) == text.value(b),
            Self::Dictionary(keys, values) => {
                let (a, b) = (keys.value(a), keys.value(b));
                a == b || values.value(a as usize) == values.value(b as usize)
            }
        }
    }
}

/// 一个 batch 里当作 label 的列，按列名排序：series key 不受 schema 演进带来的列序差异影响。
pub(super) fn label_columns(batch: &RecordBatch) -> Vec<(&str, LabelColumn<'_>)> {
    let mut columns = batch
        .schema_ref()
        .fields()
        .iter()
        .zip(batch.columns())
        .filter(|(field, _)| is_label_column(field))
        .filter_map(|(field, column)| {
            LabelColumn::of(column).map(|column| (field.name().as_str(), column))
        })
        .collect::<Vec<_>>();

    columns.sort_by_key(|(name, _)| *name);
    columns
}

/// 当作 label 的列：`_timestamp`、`value` 与存储身份列以外的文本列（或文本字典列）。
fn is_label_column(field: &Field) -> bool {
    let name = field.name().as_str();

    let text = match field.data_type() {
        DataType::Utf8 => true,
        DataType::Dictionary(key, value) => {
            **key == DataType::Int32 && matches!(**value, DataType::Utf8 | DataType::Binary)
        }
        _ => false,
    };

    name != "_timestamp" && name != "value" && !is_metric_identity_storage_field(name) && text
}

/// matchers 与 label 列的预解析绑定：每个 matcher 解析一次列下标（缺列＝label
/// 视为空串），行循环里直接读列值判断，避免先构建 LabelSet 再匹配。
pub(super) struct MatcherColumns<'m> {
    plain: Vec<(Option<usize>, &'m Matcher)>,
    or_groups: Vec<Vec<(Option<usize>, &'m Matcher)>>,
}

impl<'m> MatcherColumns<'m> {
    pub(super) fn resolve(matchers: &'m Matchers, label_cols: &[(&str, LabelColumn<'_>)]) -> Self {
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
    pub(super) fn matches(&self, label_cols: &[(&str, LabelColumn<'_>)], row: usize) -> bool {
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
    label_cols: &[(&str, LabelColumn<'_>)],
    row: usize,
) -> bool {
    if m.name == "__name__" {
        return true;
    }

    let actual = col
        .map(|i| {
            let column = &label_cols[i].1;
            if column.is_null(row) {
                ""
            } else {
                column.value(row)
            }
        })
        .unwrap_or("");

    matcher_matches_value(m, actual)
}

/// Whether two rows carry the same series: the same metric name (when the key keeps it) and, for
/// every label column, both absent or both the same value — exactly what the series key compares,
/// column by column instead of built into a string. Both rows have passed the metric and matcher
/// tests, so their metric name is present.
pub(super) fn same_series_columns(
    previous: usize,
    row: usize,
    key_has_name: bool,
    metric_name_arr: &StringArray,
    label_cols: &[(&str, LabelColumn<'_>)],
) -> bool {
    if key_has_name && metric_name_arr.value(previous) != metric_name_arr.value(row) {
        return false;
    }

    label_cols
        .iter()
        .all(|(_, column)| column.same(previous, row))
}
