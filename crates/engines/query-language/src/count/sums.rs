// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Recognizes a statement that adds up one column:
//!
//! ```sql
//! SELECT SUM(<column>) [AS …] FROM <table> [WHERE <row time bounds> [AND <column> = '<literal>' …]]
//! ```
//!
//! The result depends only on the sum over the rows that meet the conditions, so a file whose sums
//! are kept by those columns is answered from them, unread.

use sqlparser::ast::{Expr, FunctionArg, FunctionArgExpr, GroupByExpr};

use super::{
    column_name,
    conditions::{Conditions, TimeWindow, collect_conditions},
    groups::is_column,
    item_expr, plain_call, plain_select, reads_only,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlainSum {
    /// The column added up.
    pub column: String,
    /// The window `[from, to)` of WHERE, in microseconds; `None` on a side it leaves open.
    pub from: Option<i64>,
    pub to: Option<i64>,
    /// Equality conditions `(column, literal)`.
    pub filters: Vec<(String, String)>,
}

/// The conditions of `sql` when all it does is add up a column of `table`. Any other form is
/// `None`: more than one item, `DISTINCT`, `GROUP BY`, joins, subqueries, `ORDER BY`, `LIMIT` and
/// conditions other than equality and the row time's bounds.
pub fn plain_sum(sql: &str, table: &str) -> Option<PlainSum> {
    let select = plain_select(sql)?;

    let ungrouped = matches!(
        &select.group_by,
        GroupByExpr::Expressions(exprs, modifiers) if exprs.is_empty() && modifiers.is_empty()
    );

    let [item] = select.projection.as_slice() else {
        return None;
    };

    if !ungrouped || !reads_only(&select.from, table) {
        return None;
    }

    let column = summed(item_expr(item)?)?;

    let mut conditions = Conditions {
        window: Some(TimeWindow::default()),
        ..Conditions::default()
    };

    if let Some(selection) = &select.selection {
        collect_conditions(selection, &mut conditions)?;
    }

    if !conditions.contains.is_empty() {
        return None;
    }

    let window = conditions.window.unwrap_or_default();

    Some(PlainSum {
        column,
        from: window.from,
        to: window.to,
        filters: conditions.filters,
    })
}

/// The column of `SUM(<column>)`.
fn summed(expr: &Expr) -> Option<String> {
    let [FunctionArg::Unnamed(FunctionArgExpr::Expr(column))] = plain_call(expr, "sum")? else {
        return None;
    };

    is_column(column).then(|| column_name(column)).flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_column_the_window_and_the_filters() {
        let sum = plain_sum(
            "SELECT SUM(duration_ns) AS n FROM spans WHERE CAST(_timestamp AS BIGINT) >= 10 \
             AND CAST(_timestamp AS BIGINT) < 90 AND \"service.name\" = 'web'",
            "spans",
        );

        assert_eq!(
            sum,
            Some(PlainSum {
                column: "duration_ns".into(),
                from: Some(10),
                to: Some(90),
                filters: vec![("service.name".into(), "web".into())],
            })
        );

        let bare = plain_sum("SELECT sum(took) FROM spans", "spans").expect("a sum");
        assert_eq!((bare.from, bare.to), (None, None));
    }

    #[test]
    fn anything_else_is_left_to_the_engine() {
        for sql in [
            "SELECT SUM(took), COUNT(*) FROM spans",
            "SELECT SUM(DISTINCT took) FROM spans",
            "SELECT SUM(took + 1) FROM spans",
            "SELECT SUM(took) FROM spans GROUP BY service",
            "SELECT SUM(took) FROM spans LIMIT 1",
            "SELECT SUM(took) FROM spans WHERE took > 5",
            "SELECT SUM(took) FROM spans WHERE a = 'x' OR b = 'y'",
            "SELECT SUM(took) FROM spans WHERE a ILIKE '%x%'",
            "SELECT SUM(took) FROM spans WHERE a LIKE '%x%'",
            "SELECT SUM(took) FILTER (WHERE a = 'x') FROM spans",
            "SELECT AVG(took) FROM spans",
            "SELECT SUM(took) FROM other",
        ] {
            assert_eq!(plain_sum(sql, "spans"), None, "{sql}");
        }
    }
}
