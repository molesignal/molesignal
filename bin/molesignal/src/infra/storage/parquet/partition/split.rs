// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Which rows of a buffer generation go into which file. The rows are named by their numbers, and
//! a file's rows are copied out ([`take_rows`]) only when it is written, so that writing a large
//! generation holds one file's copy at a time instead of a copy of the whole.

use std::collections::BTreeMap;

use arrow::{
    array::{Array, RecordBatch, StringArray, TimestampMicrosecondArray, UInt32Array},
    compute::take,
    datatypes::{DataType, TimeUnit},
};
use domain::{storage::PartitionPolicy, stream::FieldPartitions};
use kernel::{Error, Result};

use crate::infra::storage::arrow_schema::TS_COL;

/// The rows of each time partition of the dataset's persisted policy, earliest partition first,
/// in the order they have in `batch`.
pub(crate) fn rows_by_partition(
    batch: &RecordBatch,
    partition_policy: &PartitionPolicy,
) -> Result<Vec<Vec<u32>>> {
    if batch.num_rows() == 0 {
        return Ok(Vec::new());
    }

    let timestamp_index = batch
        .schema()
        .index_of(TS_COL)
        .map_err(|_| Error::internal(format!("batch missing column {TS_COL}")))?;

    let timestamp_column = batch.column(timestamp_index);

    let DataType::Timestamp(TimeUnit::Microsecond, _) = timestamp_column.data_type() else {
        return Err(Error::internal(format!(
            "{TS_COL} must be Timestamp(Microsecond), got {:?}",
            timestamp_column.data_type()
        )));
    };

    let timestamps = timestamp_column
        .as_any()
        .downcast_ref::<TimestampMicrosecondArray>()
        .ok_or_else(|| Error::internal(format!("downcast {TS_COL}")))?;

    let mut rows_by_partition: BTreeMap<i64, Vec<u32>> = BTreeMap::new();

    for row in 0..batch.num_rows() {
        if timestamps.is_null(row) {
            return Err(Error::invalid(format!(
                "{TS_COL} contains null at row {row}"
            )));
        }

        let row_index = u32::try_from(row)
            .map_err(|_| Error::invalid("record batch exceeds u32 row index capacity"))?;
        let partition = partition_policy.bucket_start_micros(timestamps.value(row));

        rows_by_partition
            .entry(partition)
            .or_default()
            .push(row_index);
    }

    Ok(rows_by_partition.into_values().collect())
}

/// `rows` of `batch` by the shard of their partition fields, lowest shard first. A field the
/// batch lacks is empty in every row. `None` when a field is not text: such a batch is written
/// without shards.
pub(crate) fn rows_by_shard(
    batch: &RecordBatch,
    rows: &[u32],
    partitions: &FieldPartitions,
) -> Option<Vec<(u16, Vec<u32>)>> {
    let schema = batch.schema();
    let mut columns = Vec::with_capacity(partitions.fields().len());

    for partition in partitions.fields() {
        let column = match schema.index_of(&partition.field) {
            Ok(index) => Some(batch.column(index).as_any().downcast_ref::<StringArray>()?),
            Err(_) => None,
        };

        columns.push(column);
    }

    let mut rows_by_shard: BTreeMap<u16, Vec<u32>> = BTreeMap::new();

    for &row in rows {
        let shard = partitions.shard_of(columns.iter().map(|column| {
            column
                .filter(|values| !values.is_null(row as usize))
                .map(|values| values.value(row as usize))
        }));

        rows_by_shard.entry(shard).or_default().push(row);
    }

    Some(rows_by_shard.into_iter().collect())
}

/// `rows` of `batch`, which are in ascending order. All of them are the batch itself, uncopied.
pub(crate) fn take_rows(batch: &RecordBatch, rows: &[u32]) -> Result<RecordBatch> {
    if rows.len() == batch.num_rows() {
        return Ok(batch.clone());
    }

    let indices = UInt32Array::from(rows.to_vec());

    let columns = batch
        .columns()
        .iter()
        .map(|column| {
            take(column.as_ref(), &indices, None)
                .map_err(|error| Error::internal(format!("partition take: {error}")))
        })
        .collect::<Result<Vec<_>>>()?;

    RecordBatch::try_new(batch.schema(), columns)
        .map_err(|error| Error::internal(format!("partition batch: {error}")))
}
