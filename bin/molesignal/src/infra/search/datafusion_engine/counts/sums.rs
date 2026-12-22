// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! `SELECT SUM(column)` over files whose minute counts add that column up: their sums, and
//! DataFusion's over the other files, make the statement's one row.

use std::{collections::HashMap, sync::Arc};

use arrow::{
    array::{Array, Int64Array, RecordBatch},
    datatypes::{DataType, SchemaRef},
};
use domain::{
    query::QueryRequest,
    storage::QueryFile,
    stream::{FieldType, StreamDefinition},
};
use kernel::{Error, Result, time::TimeRange};
use query_language::PlainSum;

use super::{
    DataFusionEngine, minutes,
    window::{narrowed, overlaps},
};
use crate::infra::storage::minute_counts::MinuteCountsKeys;

/// The column added up, the equality conditions, the window, and the sum over the files counted so
/// far.
pub(in super::super) struct Sum {
    column: String,
    filters: Vec<(String, String)>,
    window: TimeRange,
    summed: Summed,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Summed {
    /// The rows it covers: `SUM` of no rows is NULL, not 0.
    pub(super) rows: u64,
    pub(super) total: i64,
}

impl Sum {
    /// `None` when minute counts cannot hold what the statement adds up or compares.
    pub(super) fn plan(
        req: &QueryRequest,
        sum: PlainSum,
        definition: &StreamDefinition,
    ) -> Option<Self> {
        let integer = definition.schema.fields.iter().any(|field| {
            field.name == sum.column && !field.encrypted && field.data_type == FieldType::Int64
        });

        let countable = integer && minutes::answerable(&sum.filters, Some(definition));

        countable.then(|| Self {
            window: narrowed(req, sum.from, sum.to),
            column: sum.column,
            filters: sum.filters,
            summed: Summed::default(),
        })
    }

    /// Adds up the files whose minute counts answer; returns the others the window meets.
    pub(super) async fn take(
        &mut self,
        engine: &DataFusionEngine,
        files: Vec<QueryFile>,
        minute_keys: &HashMap<String, MinuteCountsKeys>,
    ) -> Vec<QueryFile> {
        let files = files
            .into_iter()
            .filter(|file| overlaps(self.window, file.time_range))
            .collect();

        minutes::sum_rows(
            engine,
            files,
            minute_keys,
            self.window,
            &self.column,
            &self.filters,
            &mut self.summed,
        )
        .await
    }

    pub(super) fn add_to(&self, batches: &mut Vec<RecordBatch>, schema: SchemaRef) -> Result<()> {
        match self.summed.rows {
            0 => Ok(()),
            _ => add_sum(batches, schema, self.summed),
        }
    }
}

/// Adds `summed` to the sum DataFusion made of the other files. `SUM` wraps on overflow there, and
/// so does this.
fn add_sum(batches: &mut Vec<RecordBatch>, schema: SchemaRef, summed: Summed) -> Result<()> {
    let integer =
        matches!(schema.fields().as_ref(), [field] if *field.data_type() == DataType::Int64);

    if !integer {
        return Err(Error::internal("a summed query must return one Int64 sum"));
    }

    let rest = batches
        .iter()
        .find(|batch| batch.num_rows() > 0)
        .and_then(|batch| batch.column(0).as_any().downcast_ref::<Int64Array>())
        .filter(|sums| sums.is_valid(0))
        .map(|sums| sums.value(0));

    let total = summed.total.wrapping_add(rest.unwrap_or(0));

    let row = RecordBatch::try_new(schema, vec![Arc::new(Int64Array::from(vec![total]))])
        .map_err(|error| Error::internal(format!("sum result: {error}")))?;

    *batches = vec![row];
    Ok(())
}

#[cfg(test)]
mod tests {
    use arrow::datatypes::{Field, Schema};

    use super::*;

    fn schema() -> SchemaRef {
        Arc::new(Schema::new(vec![Field::new("n", DataType::Int64, true)]))
    }

    fn sum(rest: Option<Option<i64>>, summed: Summed) -> Option<i64> {
        let mut batches = rest
            .map(|rest| {
                RecordBatch::try_new(schema(), vec![Arc::new(Int64Array::from(vec![rest]))])
                    .unwrap()
            })
            .into_iter()
            .collect();

        add_sum(&mut batches, schema(), summed).unwrap();

        let sums = batches[0].column(0);
        let sums = sums.as_any().downcast_ref::<Int64Array>().unwrap();
        sums.is_valid(0).then(|| sums.value(0))
    }

    #[test]
    fn the_sums_of_both_parts_are_added() {
        let summed = Summed { rows: 2, total: 40 };

        assert_eq!(sum(Some(Some(2)), summed), Some(42));
        assert_eq!(sum(Some(None), summed), Some(40));
        assert_eq!(sum(None, summed), Some(40));
        assert_eq!(sum(Some(None), Summed { rows: 3, total: 0 }), Some(0));
    }
}
