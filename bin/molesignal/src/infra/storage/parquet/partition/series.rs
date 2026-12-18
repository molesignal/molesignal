// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! The rank of each row's series among the series of a batch, in the storage order of the columns
//! that tell series apart. A batch of metric samples holds a few thousand series and many rows of
//! each: ranking the series once and sorting rows by rank compares text only when grouping rows,
//! where sorting every row by every label column compared it at each step of the sort.

use std::hash::{BuildHasher, Hash, Hasher};

use arrow::{
    array::{Array, AsArray, StringArray, UInt32Array},
    compute::{SortColumn, lexsort_to_indices, take},
    datatypes::DataType,
};
use hashbrown::{DefaultHashBuilder, HashTable};
use kernel::{Error, Result};

/// A rank per row: rows of the same series share one, and ranks ascend in the order `columns`
/// sort the series. `None` when a column is not plain text, which keeps the plain sort.
pub(super) fn ranks(columns: &[SortColumn]) -> Result<Option<UInt32Array>> {
    if columns.is_empty()
        || columns
            .iter()
            .any(|column| column.values.data_type() != &DataType::Utf8)
    {
        return Ok(None);
    }

    let texts = columns
        .iter()
        .map(|column| column.values.as_string::<i32>())
        .collect::<Vec<_>>();

    let (groups, first_rows) = group_rows(&texts)?;

    // The series in sort order: the columns at the first row of each, sorted as the rows would be.
    let first_rows = UInt32Array::from(first_rows);

    let firsts = columns
        .iter()
        .map(|column| {
            take(column.values.as_ref(), &first_rows, None)
                .map(|values| SortColumn {
                    values,
                    options: column.options,
                })
                .map_err(|error| Error::internal(format!("series ranks take: {error}")))
        })
        .collect::<Result<Vec<_>>>()?;

    let order = lexsort_to_indices(&firsts, None)
        .map_err(|error| Error::internal(format!("series ranks sort: {error}")))?;

    let mut rank_of = vec![0_u32; order.len()];

    for (rank, group) in order.values().iter().enumerate() {
        rank_of[*group as usize] = rank as u32;
    }

    Ok(Some(
        groups
            .into_iter()
            .map(|group| rank_of[group as usize])
            .collect(),
    ))
}

/// The series of each row, numbered in order of first appearance, and the first row of each.
fn group_rows(texts: &[&StringArray]) -> Result<(Vec<u32>, Vec<u32>)> {
    let rows = texts.first().map_or(0, |text| text.len());

    if u32::try_from(rows).is_err() {
        return Err(Error::internal("series ranks: too many rows"));
    }

    let state = DefaultHashBuilder::default();
    let mut table = HashTable::<(u64, u32)>::new();
    let mut first_rows = Vec::new();
    let mut groups = Vec::with_capacity(rows);

    for row in 0..rows {
        let hash = hash_row(&state, texts, row);
        let same = |&(_, group): &(u64, u32)| same_row(texts, first_rows[group as usize], row);

        let group = match table.find(hash, same) {
            Some(&(_, group)) => group,
            None => {
                let group = first_rows.len() as u32;
                table.insert_unique(hash, (hash, group), |&(hash, _)| hash);
                first_rows.push(row as u32);
                group
            }
        };

        groups.push(group);
    }

    Ok((groups, first_rows))
}

fn hash_row(state: &DefaultHashBuilder, texts: &[&StringArray], row: usize) -> u64 {
    let mut hasher = state.build_hasher();

    for text in texts {
        text.is_valid(row)
            .then(|| text.value(row))
            .hash(&mut hasher);
    }

    hasher.finish()
}

fn same_row(texts: &[&StringArray], left: u32, right: usize) -> bool {
    let left = left as usize;

    texts.iter().all(|text| {
        text.is_valid(left) == text.is_valid(right)
            && (text.is_null(left) || text.value(left) == text.value(right))
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::infra::storage::parquet::partition::STORAGE_SORT;

    fn column(values: &[Option<&str>]) -> SortColumn {
        SortColumn {
            values: Arc::new(StringArray::from(values.to_vec())),
            options: Some(STORAGE_SORT),
        }
    }

    /// Rows of a series share a rank, and sorting by rank orders rows as sorting by every column.
    #[test]
    fn ranks_order_rows_as_the_columns_do() {
        let names = [
            Some("b"),
            Some("a"),
            Some("b"),
            None,
            Some("a"),
            Some("b"),
            None,
        ];
        let labels = [
            Some("x"),
            Some("y"),
            Some("x"),
            Some("x"),
            None,
            Some("y"),
            Some("x"),
        ];
        let columns = [column(&names), column(&labels)];

        let ranks = ranks(&columns).unwrap().unwrap();
        let by_rank = lexsort_to_indices(
            &[SortColumn {
                values: Arc::new(ranks.clone()),
                options: None,
            }],
            None,
        )
        .unwrap();

        let by_columns = lexsort_to_indices(&columns, None).unwrap();
        let key = |row: &u32| (names[*row as usize], labels[*row as usize]);

        assert_eq!(
            by_rank.values().iter().map(key).collect::<Vec<_>>(),
            by_columns.values().iter().map(key).collect::<Vec<_>>()
        );

        assert_eq!(ranks.value(0), ranks.value(2));
        assert_eq!(ranks.value(3), ranks.value(6));
        assert_eq!(ranks.iter().flatten().max(), Some(4));
    }

    #[test]
    fn columns_other_than_text_keep_the_plain_sort() {
        let numbers = SortColumn {
            values: Arc::new(arrow::array::Int64Array::from(vec![1, 2])),
            options: Some(STORAGE_SORT),
        };

        assert!(ranks(&[numbers]).unwrap().is_none());
    }
}
