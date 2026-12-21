// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! The samples an instant aggregation groups. `sum by (service) (rate(m[5m]))` looks at one label
//! of each series, while a label set of every label is a dozen small allocations per series and
//! took longer than the samples of a short window. So the selector under such an aggregation is
//! told which labels are asked for, and gives its series only those.

use super::*;

impl PromQLEngine {
    /// The value of the aggregation's operand, its series with at least the labels the aggregation
    /// groups by.
    pub(in crate::infra::query::promql) async fn aggregate_input(
        &self,
        agg: &AggregateExpr,
        req: &QueryRequest,
        at_us: i64,
    ) -> Result<InstantVector> {
        let mut operand = agg.expr.as_ref();

        while let Expr::Paren(paren) = operand {
            operand = &paren.expr;
        }

        match (labels_grouped_by(agg), operand) {
            (Some(kept), Expr::VectorSelector(vs)) => {
                self.eval_instant_vector(vs, req, at_us, Some(kept)).await
            }
            (Some(kept), Expr::Call(call)) if is_rate_function(call.func.name) => self
                .eval_rate(call, req, at_us, Some(kept))
                .await
                .and_then(|vector| after_function_instant(call.func.name, vector)),
            _ => Box::pin(self.eval(&agg.expr, req, at_us)).await,
        }
    }

    /// instant vector selector：取 (at_us - 5min, at_us] 内每个 series 的最新一个样本。`kept` is as
    /// for [`scan`](Self::scan).
    pub(in crate::infra::query::promql) async fn eval_instant_vector(
        &self,
        vs: &VectorSelector,
        req: &QueryRequest,
        at_us: i64,
        kept: Option<&[String]>,
    ) -> Result<InstantVector> {
        let lookback = Duration::from_micros(STALENESS_LOOKBACK_US as u64);
        let series = self.load_matrix(vs, lookback, at_us, req, kept).await?;

        let items = series
            .into_iter()
            .filter_map(|s| s.samples.last().map(|&(_, v)| (s.labels, v)))
            .collect();

        Ok(InstantVector { items })
    }

    /// `rate`, `increase` or `irate` at one time, `__name__` not yet dropped. `kept` is as for
    /// [`scan`](Self::scan).
    pub(in crate::infra::query::promql) async fn eval_rate(
        &self,
        call: &Call,
        req: &QueryRequest,
        at_us: i64,
        kept: Option<&[String]>,
    ) -> Result<InstantVector> {
        let func_name = call.func.name;
        let arg = expr_arg(&call.args, 0, func_name)?;

        if let Expr::MatrixSelector(ms) = arg
            && let Some(vector) = self.fold_rate(func_name, ms, at_us, req, kept).await?
        {
            return Ok(vector);
        }

        let (series, window) = self.eval_matrix_input(arg, at_us, req).await?;
        Ok(apply_rate_like(func_name, series, window))
    }
}

pub(in crate::infra::query::promql) fn is_rate_function(name: &str) -> bool {
    capabilities::is_function_category(name, capabilities::FunctionCategory::Rate)
}

/// The labels an aggregation needs of its series: those of its `by`, or none when it puts every
/// series in one group. `None` when it needs them all: it returns some of its series as they are,
/// or groups by every label but a few.
fn labels_grouped_by(agg: &AggregateExpr) -> Option<&[String]> {
    let returns_series = matches!(
        agg.op.to_string().as_str(),
        "topk" | "bottomk" | "limitk" | "limit_ratio"
    );

    match &agg.modifier {
        _ if returns_series => None,
        None => Some(&[]),
        Some(LabelModifier::Include(labels)) => Some(&labels.labels),
        Some(LabelModifier::Exclude(_)) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grouped_by(query: &str) -> Option<Vec<String>> {
        let Expr::Aggregate(agg) = parser::parse(query).unwrap() else {
            panic!("not an aggregation: {query}");
        };

        labels_grouped_by(&agg).map(<[String]>::to_vec)
    }

    #[test]
    fn only_an_aggregation_that_drops_its_series_says_which_labels_it_needs() {
        assert_eq!(grouped_by("sum(up)"), Some(vec![]));
        assert_eq!(
            grouped_by("quantile by (zone, host) (0.9, up)"),
            Some(vec!["zone".into(), "host".into()])
        );

        for query in [
            "sum without (host) (up)",
            "topk(3, up)",
            "bottomk by (zone) (3, up)",
            "limitk(3, up)",
            "limit_ratio(0.5, up)",
        ] {
            assert_eq!(grouped_by(query), None, "{query}");
        }
    }
}
