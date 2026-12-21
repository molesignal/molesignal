// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! The time window a scan reads rows through: the request's, narrowed by the statement's own
//! bounds on the row time.
//!
//! The scan answers for those bounds exactly, so DataFusion drops them from the statement and no
//! reader evaluates them row by row: a file whose rows all lie in the window is read without
//! looking at its times, and only the files the window cuts are filtered, once.

use arrow::{
    array::{Array, AsArray, BooleanArray, RecordBatch},
    compute::filter_record_batch,
    datatypes::{DataType, TimestampMicrosecondType},
};
use datafusion::{
    common::ScalarValue,
    error::Result,
    logical_expr::{BinaryExpr, Cast, Expr, Operator},
};
use kernel::time::{TimeRange, TimestampMicros};

use crate::infra::storage::arrow_schema::TS_COL;

/// `window` narrowed to the rows for which `filter` holds, when `filter` compares the row time with
/// a number of microseconds; `None` for any other filter.
pub(super) fn narrowed(window: TimeRange, filter: &Expr) -> Option<TimeRange> {
    let Expr::BinaryExpr(BinaryExpr { left, op, right }) = filter else {
        return None;
    };

    let (op, bound) = match (is_row_time(left), is_row_time(right)) {
        (true, false) => (*op, micros(right)?),
        (false, true) => (op.swap()?, micros(left)?),
        _ => return None,
    };

    // Times are whole microseconds: `> n` is `>= n + 1`, `<= n` is `< n + 1`.
    let (from, to) = match op {
        Operator::GtEq => (Some(bound), None),
        Operator::Gt => (Some(bound.checked_add(1)?), None),
        Operator::Lt => (None, Some(bound)),
        Operator::LtEq => (None, Some(bound.checked_add(1)?)),
        Operator::Eq => (Some(bound), Some(bound.checked_add(1)?)),
        _ => return None,
    };

    let start = from.map_or(window.start.0, |from| from.max(window.start.0));
    let end = to.map_or(window.end.0, |to| to.min(window.end.0));

    Some(TimeRange::new(
        TimestampMicros(start),
        // A window that holds no time stays empty instead of running backwards.
        TimestampMicros(end.max(start)),
    ))
}

/// The rows of `batches` whose time lies in `window`. The schema's row time is a microsecond
/// timestamp no row leaves out; a batch without such a column is kept whole.
pub(super) fn rows_within(batches: &[RecordBatch], window: TimeRange) -> Result<Vec<RecordBatch>> {
    let mut kept = Vec::with_capacity(batches.len());

    for batch in batches {
        let times = batch
            .column_by_name(TS_COL)
            .and_then(|column| column.as_primitive_opt::<TimestampMicrosecondType>());

        let Some(times) = times else {
            kept.push(batch.clone());
            continue;
        };

        let inside = |time: i64| window.start.0 <= time && time < window.end.0;

        if times.null_count() == 0 && times.values().iter().all(|&time| inside(time)) {
            kept.push(batch.clone());
            continue;
        }

        let mask: BooleanArray = times
            .iter()
            .map(|time| Some(time.is_some_and(inside)))
            .collect();

        let rows = filter_record_batch(batch, &mask)?;

        if rows.num_rows() > 0 {
            kept.push(rows);
        }
    }

    Ok(kept)
}

/// The row time itself, or as a number of microseconds.
fn is_row_time(expr: &Expr) -> bool {
    match expr {
        Expr::Column(column) => column.name == TS_COL,
        Expr::Cast(Cast { expr, field }) if field.data_type() == &DataType::Int64 => {
            matches!(expr.as_ref(), Expr::Column(column) if column.name == TS_COL)
        }
        _ => false,
    }
}

fn micros(expr: &Expr) -> Option<i64> {
    match expr {
        Expr::Literal(ScalarValue::TimestampMicrosecond(value, _), _) => *value,
        Expr::Literal(ScalarValue::Int64(value), _) => *value,
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::{
        array::{Int64Array, TimestampMicrosecondArray},
        datatypes::{Field, Schema, TimeUnit},
    };
    use datafusion::prelude::{cast, col, lit};

    use super::*;

    fn window(start: i64, end: i64) -> TimeRange {
        TimeRange::new(TimestampMicros(start), TimestampMicros(end))
    }

    fn time(micros: i64) -> Expr {
        lit(ScalarValue::TimestampMicrosecond(
            Some(micros),
            Some("UTC".into()),
        ))
    }

    #[test]
    fn bounds_on_the_row_time_narrow_the_window_either_way_round() {
        let request = window(100, 200);
        let row_time = || col(TS_COL);
        let as_number = || cast(col(TS_COL), DataType::Int64);

        for (filter, expected) in [
            (row_time().gt_eq(time(120)), window(120, 200)),
            (row_time().gt(time(120)), window(121, 200)),
            (row_time().lt(time(180)), window(100, 180)),
            (row_time().lt_eq(time(180)), window(100, 181)),
            (row_time().eq(time(150)), window(150, 151)),
            (time(120).lt_eq(row_time()), window(120, 200)),
            (as_number().gt_eq(lit(120_i64)), window(120, 200)),
            // Looser than the request, which still holds.
            (row_time().gt_eq(time(50)), window(100, 200)),
            // Holds for no time of the request.
            (row_time().lt(time(50)), window(100, 100)),
        ] {
            assert_eq!(narrowed(request, &filter), Some(expected), "{filter}");
        }
    }

    #[test]
    fn other_filters_stay_with_the_statement() {
        let request = window(100, 200);

        for filter in [
            col("value").gt_eq(lit(120_i64)),
            col(TS_COL).not_eq(time(120)),
            col(TS_COL).gt_eq(col("value")),
            col(TS_COL).gt_eq(lit(ScalarValue::TimestampMicrosecond(None, None))),
            col(TS_COL).gt_eq(time(120)).or(col("value").eq(lit(1_i64))),
            cast(col(TS_COL), DataType::Utf8).eq(lit("x")),
        ] {
            assert_eq!(narrowed(request, &filter), None, "{filter}");
        }
    }

    #[test]
    fn buffered_rows_outside_the_window_are_left_out() {
        let schema = Arc::new(Schema::new(vec![
            Field::new(
                TS_COL,
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
            Field::new("value", DataType::Int64, false),
        ]));

        let batch = |times: Vec<i64>| {
            RecordBatch::try_new(
                schema.clone(),
                vec![
                    Arc::new(TimestampMicrosecondArray::from(times.clone()).with_timezone("UTC")),
                    Arc::new(Int64Array::from(times)),
                ],
            )
            .unwrap()
        };

        let kept = rows_within(
            &[
                batch(vec![110, 105]),
                batch(vec![210, 199, 100, 99]),
                batch(vec![5]),
            ],
            window(100, 200),
        )
        .unwrap();

        assert_eq!(kept, [batch(vec![110, 105]), batch(vec![199, 100])]);
    }
}
