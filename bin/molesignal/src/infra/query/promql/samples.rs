// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! 读一个选择器的样本：持有其指标的流里，时间窗内的样本文件同时读几个，只读该指标及其等值
//! label 所在的页；再在内存里按指标名与 matchers 过滤、按 label 分组成 series。

use domain::metrics::{METRIC_NAME_FIELD, is_metric_label_name};
use futures::{StreamExt, TryStreamExt, stream};
use kernel::time::TimestampMicros;
use tokio_util::task::AbortOnDropHandle;
use tracing::Instrument;

use super::*;
use crate::infra::query::scan_limit::ensure_within_scan_limit;

/// 同时读的样本文件数。对象存储上每个文件至少一次往返，一个接一个读时延迟随文件数相加。
const CONCURRENT_FILE_READS: usize = 8;

impl PromQLEngine {
    /// 拉取整个查询时间范围，以及 range 函数计算所需的前置窗口。
    pub(super) async fn load_matrix_for_query_range(
        &self,
        vs: &VectorSelector,
        matrix_range: Duration,
        req: &QueryRequest,
    ) -> Result<Vec<Series>> {
        let span_us = req
            .time_range
            .end
            .0
            .saturating_sub(req.time_range.start.0)
            .max(1);

        let matrix_us = (matrix_range.as_micros() as i64).max(1);
        let total_us = span_us.saturating_add(matrix_us).max(1);

        self.load_matrix(
            vs,
            Duration::from_micros(total_us as u64),
            req.time_range.end.0,
            req,
        )
        .await
    }

    /// 从 `(at_us - range, at_us]` 拉一个 matrix（每个 series 的样本序列）。
    /// 实现：按 QueryFile 裁剪时间窗，同时读几个文件；Parquet 只投影 timestamp/value/label 列，
    /// 按 row group 统计与页索引跳过别的指标和窗口外的部分，再在内存按指标名与 matchers 过滤、
    /// 按 labels 分组。读到的行数超过 `max_scan_rows` 时停下并报错。
    pub(super) async fn load_matrix(
        &self,
        vs: &VectorSelector,
        range: Duration,
        at_us: i64,
        req: &QueryRequest,
    ) -> Result<Vec<Series>> {
        let filter = MetricFilter::of(vs);

        // 选择器上的 `@` / `offset` 修饰：先把求值时刻平移到生效时刻。
        let at_us = effective_eval_time(vs, at_us, req);
        let range_us = range.as_micros() as i64;
        let start_us = at_us - range_us;
        let window = TimeRange::new(TimestampMicros(start_us), TimestampMicros(at_us));
        let sources = self.metric_sources(&req.org_id, &filter, window).await?;

        // 样本文件只能从请求组织自己的对象前缀读取。
        let store = scoped_to_org(self.object_store.clone(), &req.org_id);
        let reader = Arc::new(ParquetReader::new(store.clone()));
        let lease = budget::current();
        let max_samples = selector_sample_cap(lease.as_deref());
        let mut builder = SeriesBuilder::new(&vs.matchers, &filter, start_us, at_us, max_samples);
        let mut rows = 0_u64;

        for source in &sources {
            let storage = self
                .metric_files(&req.org_id, &source.stream, window)
                .await?;

            let projection = source.sample_columns.clone().map(Arc::<[String]>::from);
            let equals = Arc::<[(String, String)]>::from(page_equals(&filter, &vs.matchers));

            // 流里放拥有所有权的 key：future 借用 `storage.files` 的元素会让 `Send` 推断失败。
            let files = storage
                .files
                .iter()
                .map(|fm| (fm.object_key.clone(), fm.size_bytes))
                .collect::<Vec<_>>();

            // Each read runs as its own task, so it finishes and hands its storage permit back
            // while this query waits for its sample budget: a read held paused inside the stream
            // kept its permit, and eight such reads held every permit of the store.
            let reads = files.into_iter().map(|(object_key, size_bytes)| {
                let read = read_file(
                    reader.clone(),
                    store.clone(),
                    object_key,
                    size_bytes,
                    (start_us, at_us),
                    projection.clone(),
                    equals.clone(),
                );

                let task = AbortOnDropHandle::new(tokio::spawn(read.in_current_span()));

                async move {
                    match task.await {
                        Ok(batches) => batches,
                        Err(error) if error.is_panic() => {
                            std::panic::resume_unwind(error.into_panic())
                        }
                        Err(error) => Err(Error::internal(format!("sample file read: {error}"))),
                    }
                }
            });

            // 按文件的顺序收齐：同一 series 同一时刻的重复样本仍以后面的文件为准。
            let mut read = stream::iter(reads).buffered(CONCURRENT_FILE_READS);

            while let Some(file_batches) = read.try_next().await? {
                rows += file_batches
                    .iter()
                    .map(|batch| batch.num_rows() as u64)
                    .sum::<u64>();

                ensure_within_scan_limit(rows, self.max_scan_rows)?;

                // Each file is folded into series as soon as it is read and its batches dropped:
                // holding every batch of the window as well as the series doubled the peak.
                fold(&mut builder, lease.as_deref(), &file_batches).await?;
            }

            fold(&mut builder, lease.as_deref(), &storage.buffered_batches).await?;
        }

        Ok(builder.finish())
    }
}

/// The most samples one selector may materialize. A query holding a lease is bounded by the memory
/// budget it charges, which follows the node's memory and can be configured; a fixed count as well
/// refused queries the budget had room for, such as a day of every bucket of a histogram.
fn selector_sample_cap(lease: Option<&budget::Lease>) -> usize {
    match lease {
        Some(_) => usize::MAX,
        None => MAX_MATRIX_SAMPLES,
    }
}

/// The columns and values a sample row must equal to be selected: the metric, and every label a
/// selector matches with `=` to a non-empty value. A file keeps each series' rows together (see
/// `storage_sort_column_names`), so these skip the pages of the other series. An empty value also
/// matches a missing label, and an `or` group need not hold, so neither is a page test.
fn page_equals(filter: &MetricFilter, matchers: &Matchers) -> Vec<(String, String)> {
    let name = filter
        .name()
        .map(|name| (METRIC_NAME_FIELD.to_string(), name.to_string()));

    let labels = matchers
        .matchers
        .iter()
        .filter(|matcher| {
            matches!(matcher.op, MatchOp::Equal)
                && !matcher.value.is_empty()
                && is_metric_label_name(&matcher.name)
        })
        .map(|matcher| (matcher.name.clone(), matcher.value.clone()));

    name.into_iter().chain(labels).collect()
}

/// Reads one sample file: only the row groups and pages that may hold the window and the rows
/// `equals` asks for.
async fn read_file(
    reader: Arc<ParquetReader>,
    store: Arc<dyn ObjectStore>,
    object_key: String,
    size_bytes: u64,
    (start_us, at_us): (i64, i64),
    projection: Option<Arc<[String]>>,
    equals: Arc<[(String, String)]>,
) -> Result<Vec<RecordBatch>> {
    // 时间窗口下推：边界文件只解码与窗口相交的 row group 与页（裁剪的窗口左闭右开，样本窗口含
    // 右端）；QueryFile 里的权威 size 避免每文件再做一次 HEAD。
    let equals = equals
        .iter()
        .map(|(column, value)| (column.as_str(), value.as_str()))
        .collect::<Vec<_>>();

    let mut options = ReadOptions::new()
        .with_time_range(start_us, at_us.saturating_add(1))
        .with_known_size(size_bytes)
        .with_equals(&equals);

    let columns = projection
        .as_deref()
        .map(|columns| columns.iter().map(String::as_str).collect::<Vec<_>>());

    if let Some(columns) = columns.as_deref() {
        options = options.with_columns(columns);
    }

    reader.read_from_store(store, &object_key, options).await
}

/// Folds batches into the series and charges the samples they added to the query's lease.
async fn fold(
    builder: &mut SeriesBuilder<'_>,
    lease: Option<&budget::Lease>,
    batches: &[RecordBatch],
) -> Result<()> {
    let mut added = 0;

    for batch in batches {
        added += builder.push(batch)?;
    }

    if let Some(lease) = lease {
        lease.charge(added).await?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_selector_is_bounded_by_the_budget_when_the_query_has_one() {
        let lease = SampleBudget::new(1024 * 1024).lease();

        assert_eq!(selector_sample_cap(Some(lease.as_ref())), usize::MAX);
        assert_eq!(selector_sample_cap(None), MAX_MATRIX_SAMPLES);
    }
}
