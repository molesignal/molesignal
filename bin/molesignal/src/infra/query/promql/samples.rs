// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! 读一个选择器的样本：持有其指标的流里，时间窗内的样本文件同时读几个。带 series 索引的文件先在
//! 索引上选出 series，只解码它们那些行的时间与值；其余文件只读该指标及其等值 label 所在的页，再在
//! 内存里按指标名与 matchers 过滤、按 label 分组成 series。

use std::collections::VecDeque;

use domain::metrics::{METRIC_NAME_FIELD, is_metric_label_name};
use futures::{StreamExt, TryStreamExt, stream, stream::BoxStream};
use kernel::time::TimestampMicros;
use tokio::sync::mpsc;
use tokio_util::task::AbortOnDropHandle;
use tracing::Instrument;

use super::*;
use crate::infra::{
    query::{
        scan::morsels,
        scan_limit::ensure_within_scan_limit,
        stats::{self, Path as StatsPath, Stage},
    },
    storage::{index_bundle::SectionRef, series_index::SeriesIndexCache},
};

mod indexed;
mod parallel;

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
            None,
        )
        .await
    }

    /// 从 `(at_us - range, at_us]` 拉一个 matrix（每个 series 的样本序列）。读到的行数超过
    /// `max_scan_rows` 时停下并报错。`kept` is as for [`scan`](Self::scan).
    pub(super) async fn load_matrix(
        &self,
        vs: &VectorSelector,
        range: Duration,
        at_us: i64,
        req: &QueryRequest,
        kept: Option<&[String]>,
    ) -> Result<Vec<Series>> {
        let Some(scanned) = self.scan::<Series>(vs, range, at_us, req, kept).await? else {
            return Err(Error::internal(
                "a selector read that keeps its samples was given up",
            ));
        };

        Ok(into_series(scanned))
    }

    /// Reads a selector's samples in `(at_us - range, at_us]` into one sink per series, or `None`
    /// when a sink gave up because the samples came out of time order.
    /// 实现：按 QueryFile 裁剪时间窗，同时读几个文件（见 [`parallel`] 与 [`indexed`]）；没有 series
    /// 索引的文件只投影 timestamp/value/label 列，按 row group 统计与页索引跳过别的指标和窗口外的
    /// 部分。
    ///
    /// `kept` names the only labels of a series its caller looks at; the series may come without
    /// the others, and then several come with the same labels. `None` keeps all of them.
    pub(super) async fn scan<S: SeriesSink + Send + 'static>(
        &self,
        vs: &VectorSelector,
        range: Duration,
        at_us: i64,
        req: &QueryRequest,
        kept: Option<&[String]>,
    ) -> Result<Option<Vec<(LabelSet, S)>>> {
        let filter = MetricFilter::of(vs);

        // Series of several metrics keep all their labels: dropping the name must still find the
        // ones that differ in nothing else.
        let kept = kept.filter(|_| filter.name().is_some());

        // 选择器上的 `@` / `offset` 修饰：先把求值时刻平移到生效时刻。
        let at_us = effective_eval_time(vs, at_us, req);
        let range_us = range.as_micros() as i64;
        let start_us = at_us - range_us;
        let window = TimeRange::new(TimestampMicros(start_us), TimestampMicros(at_us));
        let sources = self.metric_sources(&req.org_id, &filter, window).await?;

        // 样本文件只能从请求组织自己的对象前缀读取。
        let store = scoped_to_org(self.object_store.clone(), &req.org_id);
        let reader = Arc::new(ParquetReader::new(store.clone()).with_footers(self.footers.clone()));
        let lease = budget::current();
        let stats = stats::current();
        let max_samples = selector_sample_cap(lease.as_deref());

        let selector = Selector {
            matchers: Arc::new(vs.matchers.clone()),
            filter: Arc::new(filter.clone()),
        };

        let mut builder =
            SeriesBuilder::<S>::new(&vs.matchers, &filter, start_us, at_us, max_samples);
        let mut rows = 0_u64;

        for source in &sources {
            stats::files(stats.as_deref(), Stage::Candidates, &source.files);

            // 流里放拥有所有权的 key：future 借用 `source.files` 的元素会让 `Send` 推断失败。
            let mut files = source
                .files
                .iter()
                .map(|fm| SampleFile {
                    object_key: fm.object_key.clone(),
                    size_bytes: fm.size_bytes,
                    first_us: fm.time_range.start.0,
                    series_key: source.series_keys.get(&fm.id.0).cloned(),
                    cut: S::MATERIALIZES
                        && (fm.time_range.start.0 <= start_us || fm.time_range.end.0 > at_us),
                })
                .collect::<Vec<_>>();

            let read = FileRead {
                reader: reader.clone(),
                store: store.clone(),
                window: (start_us, at_us),
                projection: source.sample_columns.clone().map(Arc::<[String]>::from),
                equals: Arc::from(page_equals(&filter, &vs.matchers)),
                series: self.series_indexes.clone(),
                width: self.width,
            };

            // The batches not yet written to a file come after the files and may hold any time.
            let after_files = earliest_time(&source.buffered_batches).unwrap_or(i64::MAX);

            // A fold needs each series' samples in time order. Runs of files that follow each other
            // are read on their own and joined, the files of a run that overlap, those of an hour
            // not yet compacted, by one task. The files that reach the buffered rows are read
            // together in time order before them.
            let (runs, overlapping) = if S::MATERIALIZES {
                let runs = files.drain(..).map(|file| vec![file]).collect();
                (runs, Vec::new())
            } else {
                let runs = morsels::time_runs(source.files.iter().map(|file| file.time_range));
                let joined = parallel::before(&source.files, &runs, after_files);
                let overlapping = files.split_off(joined);
                (morsels::in_runs(files, &runs), overlapping)
            };

            record_paths(stats.as_deref(), &runs, &overlapping);

            let joined = read
                .joined_files(runs, &selector, &mut builder, lease.as_ref(), |read_rows| {
                    rows += read_rows;

                    if S::MATERIALIZES {
                        ensure_within_scan_limit(rows, self.max_scan_rows)?;
                    }

                    Ok(())
                })
                .await?;

            if !joined {
                return Ok(None);
            }

            if !read
                .streamed_files(overlapping, after_files, &mut builder, lease.as_deref())
                .await?
            {
                return Ok(None);
            }

            // Buffered rows may come in any order: they are held, then folded in time order.
            builder.read_until(i64::MIN);

            if !fold(&mut builder, lease.as_deref(), &source.buffered_batches).await? {
                return Ok(None);
            }
        }

        Ok(Some(builder.finish(kept)))
    }
}

/// Records how the files of `runs` and the `overlapping` ones are read.
fn record_paths(
    stats: Option<&stats::QueryStats>,
    runs: &[Vec<SampleFile>],
    overlapping: &[SampleFile],
) {
    let (indexed, pages) = runs
        .iter()
        .flatten()
        .partition::<Vec<_>, _>(|file| file.series_key.is_some());

    stats::path(stats, StatsPath::SeriesIndex, indexed.len());
    stats::path(stats, StatsPath::SamplePages, pages.len());
    stats::path(stats, StatsPath::Overlapping, overlapping.len());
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

/// Batches of one file a streamed read holds before the fold takes them.
const STREAMED_BATCHES: usize = 4;

/// The fewest rows a file's kept pages must hold for a cut file to be read through a time filter.
const TIME_FILTER_MIN_ROWS: usize = 64 * 1024;

/// What a selector selects, shared by the tasks that read for it.
#[derive(Clone)]
struct Selector {
    matchers: Arc<Matchers>,
    filter: Arc<MetricFilter>,
}

/// A sample file a selector reads, with what the read needs of its catalog row.
#[derive(Clone)]
struct SampleFile {
    object_key: String,
    size_bytes: u64,
    /// Where its series index lies, if it has one.
    series_key: Option<SectionRef>,
    /// The time of its first sample: no file read after it starts before it.
    first_us: i64,
    /// Whether the selector's window cuts it and the scan keeps the samples it reads, so that only
    /// its rows inside the window are decoded. A fold reads labels as dictionary keys and drops a
    /// row outside the window for little; a scan that keeps samples sorts every one it takes.
    cut: bool,
}

/// How a selector reads its sample files: only the row groups and pages that may hold the window
/// and the rows `equals` asks for, and only the columns of the projection.
#[derive(Clone)]
struct FileRead {
    reader: Arc<ParquetReader>,
    store: Arc<dyn ObjectStore>,
    window: (i64, i64),
    projection: Option<Arc<[String]>>,
    equals: Arc<[(String, String)]>,
    series: SeriesIndexCache,
    /// Parts read at once: the threads the query reads with (see [`morsels::width`]). On object
    /// storage each file costs at least one round trip, which add up when files are read one by
    /// one.
    width: usize,
}

impl FileRead {
    /// Reads the files a few batches at a time, several files ahead, and folds them batch by batch
    /// in the order of their first times: a fold keeps a few numbers per series, so what a read
    /// holds decides its memory, and a whole file decoded is a large share of a day of one metric.
    /// Each file is read knowing the first time of the next one, `after_files` past the last.
    async fn streamed_files<S: SeriesSink>(
        &self,
        files: Vec<SampleFile>,
        after_files: i64,
        builder: &mut SeriesBuilder<'_, S>,
        lease: Option<&budget::Lease>,
    ) -> Result<bool> {
        let bounds = files
            .iter()
            .skip(1)
            .map(|file| file.first_us)
            .chain([after_files])
            .collect::<Vec<_>>();

        let mut files = files.into_iter();
        let mut ahead = VecDeque::with_capacity(self.width);

        for bound in bounds {
            while ahead.len() < self.width
                && let Some(file) = files.next()
            {
                ahead.push_back(self.stream(file));
            }

            let Some((task, mut batches)) = ahead.pop_front() else {
                break;
            };

            builder.read_until(bound);

            let mut held = 0;

            while let Some(batch) = batches.recv().await {
                let added = builder.push(&batch?)?;
                held += added;

                if let Some(lease) = lease {
                    lease.charge(added).await?;
                }
            }

            joined(task.await)??;

            let Some(released) = builder.seal(bound) else {
                return Ok(false);
            };

            tracing::debug!(bound, held, released, "promql fold read a file");

            if let Some(lease) = lease {
                lease.release(released);
            }
        }

        Ok(true)
    }

    /// Opens one file as a stream of its batches.
    fn read(
        &self,
        file: SampleFile,
    ) -> impl Future<Output = Result<BoxStream<'static, Result<RecordBatch>>>> + Send + 'static
    {
        let (reader, store) = (self.reader.clone(), self.store.clone());
        let (start_us, at_us) = self.window;
        let (projection, equals) = (self.projection.clone(), self.equals.clone());
        let SampleFile {
            object_key,
            size_bytes,
            cut,
            ..
        } = file;

        async move {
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

            // A label repeats row after row: read as a dictionary, each distinct value is decoded
            // once per column chunk and rows compare by key.
            let labels = columns
                .iter()
                .flatten()
                .copied()
                .filter(|name| is_metric_label_name(name))
                .collect::<Vec<_>>();

            options = options.with_dictionary(&labels);

            // A window that cuts the file: decode the time of every row and the rest only of the
            // rows inside it. Pages mix a few series over the file's whole span, so a short window
            // rules no page out. A few pages, those of one series, are cheaper read whole.
            if cut {
                options = options.with_time_rows(TIME_FILTER_MIN_ROWS);
            }

            reader.stream_from_store(store, &object_key, options).await
        }
    }

    /// Reads one file in a task of its own that passes its batches on, a few at a time.
    fn stream(
        &self,
        file: SampleFile,
    ) -> (
        AbortOnDropHandle<Result<()>>,
        mpsc::Receiver<Result<RecordBatch>>,
    ) {
        let (sender, receiver) = mpsc::channel(STREAMED_BATCHES);
        let open = self.read(file);

        let read = async move {
            let mut stream = open.await?;

            while let Some(batch) = stream.next().await {
                // The scan stopped reading: it failed or gave up the fold.
                if sender.send(batch).await.is_err() {
                    break;
                }
            }

            Ok(())
        };

        let task = AbortOnDropHandle::new(tokio::spawn(read.in_current_span()));
        (task, receiver)
    }
}

/// The earliest sample time in `batches`.
fn earliest_time(batches: &[RecordBatch]) -> Option<i64> {
    batches
        .iter()
        .filter_map(|batch| {
            batch
                .column_by_name("_timestamp")?
                .as_any()
                .downcast_ref::<TimestampMicrosecondArray>()
                .and_then(arrow::compute::min)
        })
        .min()
}

/// The result of a read task: a panic goes on, as if the read had run here.
fn joined<T>(result: std::result::Result<T, tokio::task::JoinError>) -> Result<T> {
    match result {
        Ok(value) => Ok(value),
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(error) => Err(Error::internal(format!("sample file read: {error}"))),
    }
}

/// Folds the batches of one file, or the buffered batches, into the series and charges what they
/// added to the query's lease. False when a series can no longer be folded.
async fn fold<S: SeriesSink>(
    builder: &mut SeriesBuilder<'_, S>,
    lease: Option<&budget::Lease>,
    batches: &[RecordBatch],
) -> Result<bool> {
    let mut added = 0;

    for batch in batches {
        added += builder.push(batch)?;
    }

    if let Some(lease) = lease {
        lease.charge(added).await?;
    }

    let Some(released) = builder.seal(i64::MAX) else {
        return Ok(false);
    };

    if let Some(lease) = lease {
        lease.release(released);
    }

    Ok(true)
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
