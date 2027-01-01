// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Range evaluation: an expression at every step of a range query, as [`RangeVector`]s. An
//! expression the range path cannot evaluate gives `None`, and the query is evaluated at its end
//! instead.

use futures::StreamExt;

use super::*;

impl PromQLEngine {
    pub(super) async fn eval_range(
        &self,
        expr: &Expr,
        req: &QueryRequest,
    ) -> Result<Option<RangeVector>> {
        match expr {
            Expr::Paren(p) => Box::pin(self.eval_range(&p.expr, req)).await,
            Expr::Unary(unary) => self.eval_range_unary(unary, req).await,
            Expr::Binary(binary) => self.eval_range_binary(binary, req).await,
            Expr::Aggregate(agg) => self.eval_range_aggregate(agg, req).await,
            Expr::Call(call) => self
                .eval_range_call(call, req)
                .await?
                .map(|vector| after_function_range(call.func.name, vector))
                .transpose(),
            Expr::VectorSelector(vs) => self.eval_range_vector_selector(vs, req).await.map(Some),
            _ => Ok(None),
        }
    }

    async fn eval_range_unary(
        &self,
        unary: &UnaryExpr,
        req: &QueryRequest,
    ) -> Result<Option<RangeVector>> {
        let Some(inner) = Box::pin(self.eval_range(&unary.expr, req)).await? else {
            return Ok(None);
        };

        drop_name_range(negate_range_vector(inner)).map(Some)
    }

    async fn eval_range_binary(
        &self,
        binary: &BinaryExpr,
        req: &QueryRequest,
    ) -> Result<Option<RangeVector>> {
        validate_binary_modifier(binary)?;

        let lhs_is_scalar = expr_is_scalar(binary.lhs.as_ref());
        let rhs_is_scalar = expr_is_scalar(binary.rhs.as_ref());

        match (lhs_is_scalar, rhs_is_scalar) {
            (true, true) => Ok(None),
            (true, false) => {
                let lhs =
                    Box::pin(self.eval(binary.lhs.as_ref(), req, req.time_range.end.0)).await?;
                let lhs = scalar_value(lhs, "binary lhs")?;

                let Some(rhs) = Box::pin(self.eval_range(binary.rhs.as_ref(), req)).await? else {
                    return Ok(None);
                };

                apply_binary_range_scalar(binary, lhs, rhs, true).map(Some)
            }
            (false, true) => {
                let Some(lhs) = Box::pin(self.eval_range(binary.lhs.as_ref(), req)).await? else {
                    return Ok(None);
                };

                let rhs =
                    Box::pin(self.eval(binary.rhs.as_ref(), req, req.time_range.end.0)).await?;
                let rhs = scalar_value(rhs, "binary rhs")?;
                apply_binary_range_scalar(binary, rhs, lhs, false).map(Some)
            }
            (false, false) => {
                let Some(lhs) = Box::pin(self.eval_range(binary.lhs.as_ref(), req)).await? else {
                    return Ok(None);
                };

                let Some(rhs) = Box::pin(self.eval_range(binary.rhs.as_ref(), req)).await? else {
                    return Ok(None);
                };

                apply_binary_range(binary, lhs, rhs).map(Some)
            }
        }
    }

    async fn eval_range_aggregate(
        &self,
        agg: &AggregateExpr,
        req: &QueryRequest,
    ) -> Result<Option<RangeVector>> {
        let op_name = agg.op.to_string();
        let modifier = agg.modifier.clone();

        if let Some(fold) = StepFold::of(op_name.as_str()) {
            return self.eval_range_folded(agg, fold, req).await;
        }

        let Some(inner) = Box::pin(self.eval_range(&agg.expr, req)).await? else {
            return Ok(None);
        };

        match op_name.as_str() {
            "topk" | "bottomk" => {
                let k = self
                    .eval_aggregate_param(agg, req, req.time_range.end.0)
                    .await?;

                return apply_topk_bottomk_range(op_name.as_str(), k, inner, modifier.as_ref())
                    .map(Some);
            }
            "limitk" => {
                let k = self
                    .eval_aggregate_param(agg, req, req.time_range.end.0)
                    .await?;

                return apply_limitk_range(k, inner, modifier.as_ref()).map(Some);
            }
            "limit_ratio" => {
                let ratio = self
                    .eval_aggregate_param(agg, req, req.time_range.end.0)
                    .await?;

                return apply_limit_ratio_range(ratio, inner).map(Some);
            }
            _ => {}
        }

        let param = match op_name.as_str() {
            "quantile" => Some(AggregateParam::Scalar(
                self.eval_aggregate_param(agg, req, req.time_range.end.0)
                    .await?,
            )),
            "count_values" => Some(AggregateParam::LabelName(aggregate_string_param(agg)?)),
            _ => None,
        };

        let grouped = group_range_points(&inner.points, modifier.as_ref());
        let mut points = Vec::with_capacity(grouped.len());

        for ((ts_us, labels), values) in grouped {
            for (labels, value) in
                apply_regular_aggregate(op_name.as_str(), labels, values, param.as_ref())?
            {
                points.push(RangePoint {
                    ts_us,
                    labels: Arc::new(labels),
                    value,
                });
            }
        }

        Ok(Some(RangeVector { points }))
    }

    /// An aggregation [`StepGroups`] folds. A window function of a selector of one metric, or the
    /// bare selector, read whole, is folded series by series as each is evaluated, without a
    /// point for each step of each series; any other expression is evaluated, then folded.
    async fn eval_range_folded(
        &self,
        agg: &AggregateExpr,
        fold: StepFold,
        req: &QueryRequest,
    ) -> Result<Option<RangeVector>> {
        let steps = Steps::new(
            req.time_range.start.0,
            req.time_range.end.0,
            range_step_us(req),
        );

        let mut groups = StepGroups::new(fold, agg.modifier.as_ref(), steps);

        let source = match strip_parens(&agg.expr) {
            Expr::Call(call) => match Window::of_call(call)? {
                Some((window, arg @ Expr::MatrixSelector(ms), _))
                    if ms.vs.name.is_some() && self.cacheable_matrix(arg).is_none() =>
                {
                    Some((
                        window,
                        &ms.vs,
                        ms.range,
                        !function_keeps_name(call.func.name),
                    ))
                }
                _ => None,
            },
            Expr::VectorSelector(vs) if vs.name.is_some() => Some((
                Window::Latest,
                vs,
                Duration::from_micros(STALENESS_LOOKBACK_US as u64),
                false,
            )),
            _ => None,
        };

        let Some((window, vs, range, drop_names)) = source else {
            let Some(inner) = Box::pin(self.eval_range(&agg.expr, req)).await? else {
                return Ok(None);
            };

            groups.add_vector(&inner);
            return Ok(Some(groups.into_range_vector()));
        };

        let series = self.load_parts_for_query_range(vs, range, req).await?;
        let (steps, range_us) = (Steps::of_selector(vs, req), range_micros(range));

        // The series' points are worked out on the query threads; they are added here, in the
        // order of the series, so each cell adds its values in the same order as one thread would.
        let mut chunks = std::pin::pin!(self.evaluate_series(
            series,
            move |mut labels, joined, shapes| {
                let mut points = Vec::with_capacity(steps.count());

                if drop_names {
                    drop_name(&mut labels);
                }

                window.each_joined_step(joined, shapes, steps, range_us, |ts_us, value| {
                    points.push((steps.place(ts_us) as u32, value));
                });

                (labels, points)
            }
        ));

        while let Some(chunk) = chunks.next().await {
            for (labels, points) in chunk? {
                let group = groups.group(&labels);
                groups.add_steps(group, &points);
            }
        }

        Ok(Some(groups.into_range_vector()))
    }

    async fn eval_range_call(
        &self,
        call: &Call,
        req: &QueryRequest,
    ) -> Result<Option<RangeVector>> {
        let func_name = call.func.name;

        if let Some((window, arg, key)) = Window::of_call(call)? {
            return self.eval_window_function(arg, key, window, req).await;
        }

        match func_name {
            "label_replace" => {
                let args = label_replace_args(&call.args)?;

                let Some(inner) = Box::pin(self.eval_range(&args.expr, req)).await? else {
                    return Ok(None);
                };

                Ok(Some(apply_label_replace_range(inner, &args)))
            }
            "label_join" => {
                let args = label_join_args(&call.args)?;

                let Some(inner) = Box::pin(self.eval_range(&args.expr, req)).await? else {
                    return Ok(None);
                };

                Ok(Some(apply_label_join_range(inner, &args)))
            }
            name if is_sample_math_function(name) => {
                let input_expr = expr_arg(&call.args, 0, name)?;

                let Some(inner) = Box::pin(self.eval_range(input_expr, req)).await? else {
                    return Ok(None);
                };

                let params = self
                    .sample_math_params(name, &call.args, req, req.time_range.end.0)
                    .await?;

                apply_sample_math_range(name, inner, params).map(Some)
            }
            name if is_datetime_function(name) => {
                // 无参 datetime() = vector(time())：range 路径无 series 可映射，
                // 退回 instant 求值（与 time()/scalar 等同行为）。
                if call.args.is_empty() {
                    return Ok(None);
                }

                let input_expr = expr_arg(&call.args, 0, name)?;

                let Some(inner) = Box::pin(self.eval_range(input_expr, req)).await? else {
                    return Ok(None);
                };

                Ok(Some(apply_datetime_range(name, inner)))
            }
            "timestamp" => {
                let input_expr = expr_arg(&call.args, 0, "timestamp")?;

                let Some(inner) = Box::pin(self.eval_range(input_expr, req)).await? else {
                    return Ok(None);
                };

                Ok(Some(apply_timestamp_range(inner)))
            }
            _ => Ok(None),
        }
    }

    /// A function of a range selector's window at every step: from the range cache where the
    /// selector may be cached, under `key`, the function's fingerprint; else read whole. `None`
    /// for a subquery.
    async fn eval_window_function(
        &self,
        arg: &Expr,
        key: String,
        window: Window,
        req: &QueryRequest,
    ) -> Result<Option<RangeVector>> {
        if let Some(ms) = self.cacheable_matrix(arg) {
            return self
                .eval_windowed_cached(&ms.vs, ms.range, &key, req, window)
                .await
                .map(Some);
        }

        let Some((series, range, steps)) = self.eval_matrix_input_range(arg, req).await? else {
            return Ok(None);
        };

        window_range(self, window, series, range_micros(range), steps)
            .await
            .map(Some)
    }

    async fn eval_range_vector_selector(
        &self,
        vs: &VectorSelector,
        req: &QueryRequest,
    ) -> Result<RangeVector> {
        // 多拉一个 staleness lookback，保证最早的步点也能向前找到样本。
        let series = self
            .load_parts_for_query_range(
                vs,
                Duration::from_micros(STALENESS_LOOKBACK_US as u64),
                req,
            )
            .await?;

        let steps = Steps::of_selector(vs, req);
        window_range(self, Window::Latest, series, STALENESS_LOOKBACK_US, steps).await
    }

    /// range 查询路径：matrix selector 一次拉整段，连同它每一步读的窗口；子查询返回 `None` 让
    /// 外层回退到 instant（避免外层步进 × 子查询步进的双重开销）。
    async fn eval_matrix_input_range(
        &self,
        arg: &Expr,
        req: &QueryRequest,
    ) -> Result<Option<(Vec<(LabelSet, SeriesParts)>, Duration, Steps)>> {
        match arg {
            Expr::MatrixSelector(ms) => {
                let series = self
                    .load_parts_for_query_range(&ms.vs, ms.range, req)
                    .await?;

                Ok(Some((series, ms.range, Steps::of_selector(&ms.vs, req))))
            }
            Expr::Subquery(_) => Ok(None),
            other => Err(Error::invalid(format!(
                "expected a range-vector argument, got {other:?}"
            ))),
        }
    }
}

/// The expression inside any brackets.
fn strip_parens(expr: &Expr) -> &Expr {
    match expr {
        Expr::Paren(paren) => strip_parens(&paren.expr),
        other => other,
    }
}
