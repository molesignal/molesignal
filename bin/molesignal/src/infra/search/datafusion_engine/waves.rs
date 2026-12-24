// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! 按行时间取前 n 行的查询：`ORDER BY _timestamp DESC LIMIT n`，升序同理。
//!
//! The page is read in waves, each over a band of the time window that starts at the page's end
//! (the window's end when descending, its start when ascending) and over the files that reach into
//! it; the time filter and the page index leave the rest of those files unread. A band is sized
//! by the rows the files hold, spread evenly over each file's span, so a wave reads about as many
//! rows whether they lie in a thousand small files or in one file merged from a day: a page of the
//! newest rows reads the tail of that file, not the whole of it.
//!
//! Where the page's rows are found before they are read (see [`super::located`]), that search already
//! stops at the page's end: the waves then take whole files, see [`Extent::WholeFiles`].
//!
//! 凑满 n 行时，第 n 行的时间就是界线：带外的行与结束早于它的文件里的行都排在它后面（升序时
//! 同理），结果与扫描全部相同；界线还落在带外、或还有文件可能有行排进来时，把带放宽到界线、
//! 补齐这些文件，再执行一遍。没凑满时带放宽到 [`WAVE_GROWTH`] 倍的行数，直到读完整个时间窗。
//!
//! 文件到要加入时才经过索引剪枝，从最新的剪起，剪掉的不读；剪枝数出了每个文件最多有几行满足
//! 条件时，第一批只加入够一页的那几个文件，带在其中放下 [`COUNTED_HEADROOM`] 页：条件只有整值
//! 等值时一批通常就够。数不出时，第一批的带至少放下 [`FIRST_WAVE_ROWS`] 行。

use std::{cmp::Reverse, collections::HashMap};

use arrow::array::{Array, RecordBatch, TimestampMicrosecondArray};
use datafusion::{
    common::tree_node::TreeNode,
    logical_expr::{Expr, FetchType, LogicalPlan, SkipType},
};
use domain::storage::QueryFile;
use kernel::time::{TimeRange, TimestampMicros};

/// 行时间列。
const TIMESTAMP_COLUMN: &str = "_timestamp";
/// 数不出命中数时，第一批的带至少放下这么多行。
const FIRST_WAVE_ROWS: u64 = 50_000;
/// 数出了命中数时，第一批的带放下一页的几倍：命中在文件的时间跨度里并不均匀，一天两头的命中
/// 可以只有全天平均的三分之一；多读几页命中比多执行一批便宜。
const COUNTED_HEADROOM: u64 = 8;
/// 没凑满一页时，下一批的带放下的行数是这一批的几倍。
const WAVE_GROWTH: u64 = 4;
/// 第一次一起剪枝的文件数，之后每次加倍：与剪枝的并发数相同，一轮读完它们的索引。
const FIRST_CHECKED_FILES: usize = 16;

/// 语句按行时间排序后取前 `fetch` 行。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TimeOrder {
    pub(super) descending: bool,
    pub(super) fetch: usize,
}

/// `plan` 是否只逐行地投影、过滤一张表，再按 `_timestamp` 排序取前 n 行，且结果里有那张表原样
/// 的 `_timestamp` 列。聚合、窗口函数、连接、子查询与 `OFFSET` 都不是：它们的结果取决于全部行。
pub(super) fn time_order(plan: &LogicalPlan) -> Option<TimeOrder> {
    let LogicalPlan::Limit(limit) = plan else {
        return None;
    };

    let (Ok(SkipType::Literal(0)), Ok(FetchType::Literal(Some(fetch)))) =
        (limit.get_skip_type(), limit.get_fetch_type())
    else {
        return None;
    };

    let LogicalPlan::Sort(sort) = limit.input.as_ref() else {
        return None;
    };

    let first = sort.expr.first()?;

    let sorts_by_time =
        matches!(&first.expr, Expr::Column(column) if column.name == TIMESTAMP_COLUMN);

    (sorts_by_time && sort.fetch.is_none() && keeps_timestamp(&sort.input)).then_some(TimeOrder {
        descending: !first.asc,
        fetch,
    })
}

/// `node` 只逐行地投影、过滤一张表，输出里的 `_timestamp` 就是表里的那一列。
fn keeps_timestamp(node: &LogicalPlan) -> bool {
    match node {
        LogicalPlan::Projection(projection) => {
            let fields = projection.schema.fields();

            let passes = fields
                .iter()
                .zip(&projection.expr)
                .any(|(field, expr)| field.name() == TIMESTAMP_COLUMN && is_timestamp(expr));

            fields.len() == projection.expr.len()
                && passes
                && projection.expr.iter().all(row_wise)
                && keeps_timestamp(&projection.input)
        }
        LogicalPlan::Filter(filter) => {
            row_wise(&filter.predicate) && keeps_timestamp(&filter.input)
        }
        LogicalPlan::SubqueryAlias(alias) => keeps_timestamp(&alias.input),
        LogicalPlan::TableScan(scan) => scan.fetch.is_none() && scan.filters.iter().all(row_wise),
        _ => false,
    }
}

fn is_timestamp(expr: &Expr) -> bool {
    let column = match expr {
        Expr::Alias(alias) => alias.expr.as_ref(),
        other => other,
    };

    matches!(column, Expr::Column(column) if column.name == TIMESTAMP_COLUMN)
}

/// 表达式只看一行：没有子查询、窗口函数或聚合。
fn row_wise(expr: &Expr) -> bool {
    let spans_rows = expr.exists(|expr| {
        Ok(matches!(
            expr,
            Expr::ScalarSubquery(_)
                | Expr::Exists(_)
                | Expr::InSubquery(_)
                | Expr::SetComparison(_)
                | Expr::OuterReferenceColumn(..)
                | Expr::WindowFunction(_)
                | Expr::AggregateFunction(_)
        ))
    });

    !spans_rows.unwrap_or(true)
}

/// How much of its files a wave reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Extent {
    /// The band of the window nearest the page's end.
    Band,
    /// All of the window.
    WholeFiles,
}

/// What the next wave has to read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Want {
    /// The first page of matches the index counted: the files that hold a page of them, and of
    /// those a band with room for [`COUNTED_HEADROOM`] pages.
    Page,
    /// This many rows: a band from the page's end of the window that the files' rows, spread evenly
    /// over each file's span, fill with them; of whole files, at least one more than the last wave.
    Reach(u64),
    /// Every row at this time or nearer the page's end.
    Boundary(i64),
    /// The whole window.
    All,
}

/// 分批读文件的计划：文件按时间排好，记着哪些已经过索引剪枝、已加入多少个。
///
/// A wave reads a band of the window that starts at the page's end (the window's end when
/// descending, its start when ascending) and the files that reach into it. A band is measured as
/// the distance from that end; the files are sorted by where they begin in that measure, so the
/// files reaching into a band come first.
pub(super) struct Waves {
    order: TimeOrder,
    extent: Extent,
    files: Vec<QueryFile>,
    /// 每个文件最多能给出的行数：剪枝数出的命中数，数不出时是文件的行数。
    reach: Vec<u64>,
    /// `files[..checked]` 已经过剪枝，剪掉的已不在其中。
    checked: usize,
    /// [`Self::unchecked`] 交出、还没交回的文件到这里为止。
    pending: usize,
    /// 下一次至少一起剪枝这么多文件。
    chunk: usize,
    taken: usize,
    /// The band the last wave read; `None` for the whole window.
    band: Option<i128>,
    /// 已经执行过一批。
    ran: bool,
    want: Want,
    /// The request's time window, its end excluded.
    window: TimeRange,
}

impl Waves {
    /// `window` 是请求的时间窗，`limit` 是请求另给的行数上限，与语句的 `LIMIT` 取小。`check` 时
    /// 文件还没剪枝：每批先用 [`Self::unchecked`] 取出要剪的文件，剪完用 [`Self::checked`] 交回。
    /// `counted` 表示剪枝会数出每个文件的命中数，第一批只读到这些命中够一页（留出余量）。
    pub(super) fn new(
        order: TimeOrder,
        mut files: Vec<QueryFile>,
        (window, extent): (TimeRange, Extent),
        limit: Option<usize>,
        check: bool,
        counted: bool,
    ) -> Self {
        if order.descending {
            files.sort_by_key(|file| Reverse((file.time_range.end.0, file.time_range.start.0)));
        } else {
            files.sort_by_key(|file| (file.time_range.start.0, file.time_range.end.0));
        }

        let order = TimeOrder {
            fetch: limit.map_or(order.fetch, |limit| limit.min(order.fetch)),
            ..order
        };

        let want = match counted {
            true => Want::Page,
            false => Want::Reach(FIRST_WAVE_ROWS.max(order.fetch as u64)),
        };

        let checked = if check { 0 } else { files.len() };

        Self {
            order,
            extent,
            reach: files.iter().map(|file| file.rows).collect(),
            files,
            checked,
            pending: checked,
            chunk: FIRST_CHECKED_FILES,
            taken: 0,
            band: None,
            ran: false,
            want,
            window,
        }
    }

    /// 下一批要的文件里还没剪枝的，至少 `chunk` 个一起交出，好一起剪。没有时为 `None`。
    pub(super) fn unchecked(&mut self) -> Option<&[QueryFile]> {
        let needed = self.needed();

        if needed <= self.checked {
            return None;
        }

        self.pending = needed
            .max(self.checked.saturating_add(self.chunk))
            .min(self.files.len());

        Some(&self.files[self.checked..self.pending])
    }

    /// 交回 [`Self::unchecked`] 交出的文件：剪枝留下的 `kept`（顺序不变），与按 object key 数出的
    /// 命中数。
    pub(super) fn checked(&mut self, kept: Vec<QueryFile>, matches: &HashMap<String, u64>) {
        let reach = kept
            .iter()
            .map(|file| {
                matches
                    .get(&file.object_key)
                    .map_or(file.rows, |rows| (*rows).min(file.rows))
            })
            .collect::<Vec<_>>();

        let count = kept.len();

        self.files.splice(self.checked..self.pending, kept);
        self.reach.splice(self.checked..self.pending, reach);
        self.checked += count;
        self.pending = self.checked;
        self.chunk = self.chunk.saturating_mul(2);
    }

    /// 这一批要执行的文件（已加入的全部，都已剪枝）与要读的时间窗。没有新文件、时间窗也没有变宽
    /// 时为 `None`：上一批的结果就是答案。在 [`Self::unchecked`] 交不出文件之后调用。
    pub(super) fn take(&mut self) -> Option<(&[QueryFile], TimeRange)> {
        let band = self.read_band();
        let taken = self.needed().min(self.checked);

        if self.ran && taken == self.taken && within(band, self.band) {
            return None;
        }

        self.taken = taken;
        self.band = band;
        self.ran = true;
        Some((&self.files[..taken], self.band_window(band)))
    }

    /// 读完这一批的结果后决定下一批要什么。`false` 表示结果已与扫描全部文件相同。
    pub(super) fn next(&mut self, batches: &[RecordBatch]) -> bool {
        let rows = batches.iter().map(RecordBatch::num_rows).sum::<usize>();

        if rows < self.order.fetch {
            let read = match self.band {
                Some(band) => self.rows_within(band) as u64,
                // The whole window of every file was read: there are no more rows.
                None if self.taken == self.files.len() => return false,
                None => self.reach[..self.taken].iter().sum(),
            };

            self.want = Want::Reach(read.max(1).saturating_mul(WAVE_GROWTH));
            return true;
        }

        // A full page: every row the band left out lies beyond its last row, and so does every row
        // of a file that ends before it. 凑满了却读不出第 n 行的时间：保守地读全部。
        self.want = match boundary(batches) {
            Some(boundary) => Want::Boundary(boundary),
            None => Want::All,
        };

        self.needed() > self.taken || !within(self.read_band(), self.band)
    }

    /// 下一批要的文件数：`files` 的前这么多个，不少于上一批。
    fn needed(&self) -> usize {
        match (self.want, self.extent) {
            (Want::Page, Extent::WholeFiles) => return self.files_holding(self.order.fetch as u64),
            (Want::Reach(rows), Extent::WholeFiles) => return self.files_holding(rows),
            _ => {}
        }

        let reaching = match self.wanted_band() {
            Some(band) => self
                .files
                .iter()
                .take_while(|file| self.span(file).0 < band)
                .count(),
            None => self.files.len(),
        };

        reaching.max(self.taken)
    }

    /// One file more than the last wave took, and more until they hold `rows` rows.
    fn files_holding(&self, rows: u64) -> usize {
        let mut count = (self.taken + 1).min(self.files.len());
        let mut held = self.reach[..count].iter().sum::<u64>();

        while count < self.files.len() && held < rows {
            held += self.reach[count];
            count += 1;
        }

        count
    }

    /// The band the next wave reads of its files; `None` for the whole window.
    fn read_band(&self) -> Option<i128> {
        match self.extent {
            Extent::Band => self.wanted_band(),
            Extent::WholeFiles => None,
        }
    }

    /// The band that holds what the next wave wants; `None` for the whole window.
    fn wanted_band(&self) -> Option<i128> {
        let band = match self.want {
            Want::Page => self.page_band()?,
            Want::Reach(rows) => self.reaching(rows as f64)?,
            Want::Boundary(time) if self.order.descending => {
                i128::from(self.window.end.0) - i128::from(time)
            }
            Want::Boundary(time) => i128::from(time) + 1 - i128::from(self.window.start.0),
            Want::All => return None,
        };

        (band < self.width()).then_some(band)
    }

    /// The band of the first page of counted matches: never past the files that hold a page of them,
    /// however few matches that leaves for the headroom.
    fn page_band(&self) -> Option<i128> {
        let page = self.order.fetch as u64;

        let holding = self.files[..self.files_holding(page)]
            .iter()
            .map(|file| self.span(file).1)
            .max()?;

        let roomy = self.reaching(page.saturating_mul(COUNTED_HEADROOM).max(1) as f64);

        Some(roomy.map_or(holding, |roomy| roomy.min(holding)))
    }

    /// The narrowest band that `rows` of the files' rows fall in, as far as their spans tell;
    /// `None` when even the whole window holds fewer.
    fn reaching(&self, rows: f64) -> Option<i128> {
        let width = self.width();

        if width <= 0 || self.rows_within(width) < rows {
            return None;
        }

        // The rows within a band never shrink as it widens.
        let (mut short, mut long) = (0, width);

        while long - short > 1 {
            let middle = short + (long - short) / 2;

            match self.rows_within(middle) < rows {
                true => short = middle,
                false => long = middle,
            }
        }

        Some(long)
    }

    /// The files' rows within `band`, each file's rows spread evenly over its span.
    fn rows_within(&self, band: i128) -> f64 {
        self.files
            .iter()
            .zip(&self.reach)
            .map(|(file, &rows)| {
                let (begin, end) = self.span(file);
                let inside = (end.min(band) - begin.max(0)).max(0);

                rows as f64 * inside as f64 / (end - begin) as f64
            })
            .sum()
    }

    /// Where `file`'s rows lie, as distances from the page's end of the window: from the nearest
    /// row on, the farthest row's distance excluded.
    fn span(&self, file: &QueryFile) -> (i128, i128) {
        let (start, end) = (
            i128::from(file.time_range.start.0),
            i128::from(file.time_range.end.0) + 1,
        );

        match self.order.descending {
            true => {
                let edge = i128::from(self.window.end.0);
                (edge - end, edge - start)
            }
            false => {
                let edge = i128::from(self.window.start.0);
                (start - edge, end - edge)
            }
        }
    }

    fn width(&self) -> i128 {
        i128::from(self.window.end.0) - i128::from(self.window.start.0)
    }

    /// The part of the window `band` covers.
    fn band_window(&self, band: Option<i128>) -> TimeRange {
        let Some(band) = band.and_then(|band| i64::try_from(band).ok()) else {
            return self.window;
        };

        match self.order.descending {
            true => TimeRange::new(TimestampMicros(self.window.end.0 - band), self.window.end),
            false => TimeRange::new(
                self.window.start,
                TimestampMicros(self.window.start.0 + band),
            ),
        }
    }
}

/// Band `inner` lies within band `outer`; `None` is the whole window.
fn within(inner: Option<i128>, outer: Option<i128>) -> bool {
    match (inner, outer) {
        (_, None) => true,
        (None, Some(_)) => false,
        (Some(inner), Some(outer)) => inner <= outer,
    }
}

/// 结果最后一行的行时间：排在第 n 位的那一行。
fn boundary(batches: &[RecordBatch]) -> Option<i64> {
    let batch = batches.iter().rev().find(|batch| batch.num_rows() > 0)?;
    let column = batch.column(batch.schema().index_of(TIMESTAMP_COLUMN).ok()?);
    let times = column
        .as_any()
        .downcast_ref::<TimestampMicrosecondArray>()?;
    let last = times.len() - 1;

    (!times.is_null(last)).then(|| times.value(last))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
    use datafusion::{datasource::MemTable, prelude::SessionContext};
    use domain::stream::StreamType;
    use kernel::{
        ids::Id,
        time::{TimeRange, TimestampMicros},
    };

    use super::*;

    async fn plan(sql: &str) -> LogicalPlan {
        let schema = Arc::new(Schema::new(vec![
            Field::new(
                TIMESTAMP_COLUMN,
                DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                false,
            ),
            Field::new("_event_id", DataType::Utf8, true),
            Field::new("level", DataType::Utf8, true),
        ]));

        let ctx = SessionContext::new();
        let table = MemTable::try_new(schema, vec![vec![]]).unwrap();
        ctx.register_table("logs", Arc::new(table)).unwrap();
        ctx.sql(sql).await.unwrap().logical_plan().clone()
    }

    fn file(start: i64, end: i64, rows: u64) -> QueryFile {
        QueryFile {
            id: Id::from_string(format!("{start}-{end}")),
            org_id: Id::from_string("org"),
            stream: "logs".into(),
            stream_type: StreamType::LOGS,
            dataset_type: domain::storage::primary_dataset_type(StreamType::LOGS).unwrap(),
            object_key: format!("objects/{start}"),
            checksum: None,
            etag: None,
            time_range: TimeRange::new(TimestampMicros(start), TimestampMicros(end)),
            rows,
            size_bytes: rows,
            min_values: Default::default(),
            max_values: Default::default(),
            value_sets: Default::default(),
            address_ranges: Default::default(),
            null_counts: Default::default(),
            indexed_at_micros: None,
            shard: None,
            clustering: Default::default(),
        }
    }

    fn page(times: &[i64]) -> Vec<RecordBatch> {
        let schema = Arc::new(Schema::new(vec![Field::new(
            TIMESTAMP_COLUMN,
            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
            false,
        )]));

        vec![
            RecordBatch::try_new(
                schema,
                vec![Arc::new(
                    TimestampMicrosecondArray::from(times.to_vec()).with_timezone("UTC"),
                )],
            )
            .unwrap(),
        ]
    }

    #[tokio::test]
    async fn recognizes_rows_ordered_by_time_and_cut_to_a_page() {
        assert_eq!(
            time_order(
                &plan(
                    "SELECT *, CAST(_timestamp AS BIGINT) AS t FROM logs WHERE level = 'error' \
                     ORDER BY _timestamp DESC NULLS LAST, _event_id DESC LIMIT 101"
                )
                .await
            ),
            Some(TimeOrder {
                descending: true,
                fetch: 101
            })
        );

        assert_eq!(
            time_order(&plan("SELECT * FROM logs ORDER BY _timestamp LIMIT 5").await),
            Some(TimeOrder {
                descending: false,
                fetch: 5
            })
        );
    }

    #[tokio::test]
    async fn rejects_queries_whose_page_depends_on_every_row() {
        for sql in [
            "SELECT * FROM logs ORDER BY _timestamp DESC",
            "SELECT * FROM logs ORDER BY _timestamp DESC LIMIT 5 OFFSET 5",
            "SELECT * FROM logs ORDER BY _event_id DESC LIMIT 5",
            "SELECT level FROM logs ORDER BY _timestamp DESC LIMIT 5",
            "SELECT level AS _timestamp FROM logs ORDER BY _timestamp DESC LIMIT 5",
            "SELECT *, count(*) OVER () AS n FROM logs ORDER BY _timestamp DESC LIMIT 5",
            "SELECT max(_timestamp) AS _timestamp FROM logs ORDER BY _timestamp DESC LIMIT 5",
            "SELECT DISTINCT * FROM logs ORDER BY _timestamp DESC LIMIT 5",
            "SELECT * FROM logs WHERE level IN (SELECT level FROM logs) \
             ORDER BY _timestamp DESC LIMIT 5",
            "SELECT * FROM (SELECT * FROM logs LIMIT 10) t ORDER BY _timestamp DESC LIMIT 5",
        ] {
            assert_eq!(time_order(&plan(sql).await), None, "{sql}");
        }
    }

    fn window(start: i64, end: i64) -> TimeRange {
        TimeRange::new(TimestampMicros(start), TimestampMicros(end))
    }

    /// Hourly files of `rows` rows each, the hours `0..hours` of a window of 100 a time unit.
    fn hourly(hours: i64, rows: u64) -> Vec<QueryFile> {
        (0..hours)
            .map(|hour| file(hour * 100, hour * 100 + 99, rows))
            .collect()
    }

    /// The next wave: how many files it reads, through what window.
    fn wave(waves: &mut Waves) -> Option<(usize, (i64, i64))> {
        waves
            .take()
            .map(|(files, window)| (files.len(), (window.start.0, window.end.0)))
    }

    #[test]
    fn waves_grow_until_the_page_fills_and_then_take_only_what_can_rank() {
        let order = TimeOrder {
            descending: true,
            fetch: 2,
        };

        // Ten hourly files of 20 000 rows, given out of order; the newest overlaps the one before.
        let mut files = hourly(10, 20_000);
        files.push(file(950, 1_050, 20_000));
        files.reverse();

        let mut waves = Waves::new(
            order,
            files.clone(),
            (window(0, 1_100), Extent::Band),
            None,
            false,
            false,
        );

        // The first wave reads the newest 50 000 rows: all of two files and half of a third.
        let (first, band) = waves.take().unwrap();
        assert_eq!(first.len(), 3);
        assert_eq!(first[0].time_range.end.0, 1_050);
        assert_eq!(band, window(850, 1_100));

        // A short page asks for four times as many rows: every file but the oldest.
        assert!(waves.next(&page(&[1_040])));
        assert_eq!(wave(&mut waves), Some((10, (100, 1_100))));

        // A full page ends inside the band: no row outside it can rank.
        let mut waves = Waves::new(
            order,
            files,
            (window(0, 1_100), Extent::Band),
            None,
            false,
            false,
        );
        assert_eq!(wave(&mut waves), Some((3, (850, 1_100))));
        assert!(!waves.next(&page(&[1_040, 900])));
        assert_eq!(wave(&mut waves), None);
    }

    #[test]
    fn a_page_from_the_oldest_rows_grows_forward_in_time() {
        let order = TimeOrder {
            descending: false,
            fetch: 1,
        };

        let mut waves = Waves::new(
            order,
            hourly(5, 60_000),
            (window(0, 500), Extent::Band),
            Some(10),
            false,
            false,
        );

        let (first, band) = waves.take().unwrap();
        assert_eq!(first[0].time_range.start.0, 0);
        assert_eq!((first.len(), band), (1, window(0, 84)));

        // 50 400 rows read, none matching: the next band holds four times as many.
        assert!(waves.next(&[]));
        assert_eq!(wave(&mut waves), Some((4, (0, 336))));
        assert!(!waves.next(&page(&[150])));
    }

    /// One file merged from a day is read from its tail: a page of its newest rows reads a band of
    /// 50 000 rows, then of four times as many, and a window cutting the file reads the tail of
    /// the window. A file of no more rows than the band reads the whole window.
    #[test]
    fn a_large_file_is_read_from_the_page_end_of_the_window() {
        let order = TimeOrder {
            descending: true,
            fetch: 2,
        };

        // A hundred rows a time unit.
        let day = vec![file(0, 86_399, 8_640_000)];

        let mut waves = Waves::new(
            order,
            day.clone(),
            (window(0, 86_400), Extent::Band),
            None,
            false,
            false,
        );
        assert_eq!(wave(&mut waves), Some((1, (85_900, 86_400))));
        assert!(waves.next(&page(&[86_399])));
        assert_eq!(wave(&mut waves), Some((1, (84_400, 86_400))));
        assert!(!waves.next(&page(&[86_399, 85_000])));
        assert_eq!(wave(&mut waves), None);

        let mut waves = Waves::new(
            order,
            day,
            (window(3_600, 7_200), Extent::Band),
            None,
            false,
            false,
        );
        assert_eq!(wave(&mut waves), Some((1, (6_700, 7_200))));

        let small = vec![file(0, 999, 1_000)];
        let mut waves = Waves::new(
            order,
            small,
            (window(0, 1_000), Extent::Band),
            None,
            false,
            false,
        );
        assert_eq!(wave(&mut waves), Some((1, (0, 1_000))));
        assert!(!waves.next(&page(&[999])));
    }

    /// Counted matches size the first wave to the files that hold a page: with 30 matching rows in
    /// each hourly file of 20 000, a page of 100 reads the newest four, and the headroom adds no
    /// fifth. Without counts the first band holds the newest 50 000 rows, from three files.
    #[test]
    fn counted_matches_size_the_first_wave_to_one_page() {
        let order = TimeOrder {
            descending: true,
            fetch: 100,
        };

        let files = hourly(10, 20_000);

        let mut waves = Waves::new(
            order,
            files.clone(),
            (window(0, 1_000), Extent::Band),
            None,
            true,
            true,
        );
        let unchecked = waves.unchecked().unwrap().to_vec();
        assert_eq!(
            unchecked.len(),
            10,
            "pruned together, up to the first chunk"
        );

        let matches = counts(&unchecked, 30);
        waves.checked(unchecked, &matches);

        assert!(waves.unchecked().is_none());
        let (first, band) = waves.take().unwrap();
        assert_eq!((first.len(), band), (4, window(600, 1_000)));
        assert_eq!(first[0].time_range.end.0, 999);

        let mut waves = Waves::new(
            order,
            files,
            (window(0, 1_000), Extent::Band),
            None,
            false,
            false,
        );
        assert_eq!(wave(&mut waves), Some((3, (750, 1_000))));
    }

    /// One large file holds many pages of counted matches: the first wave reads room for eight pages,
    /// and a page they do not fill widens the band to four times the matches.
    #[test]
    fn counted_matches_of_a_large_file_are_read_from_its_end() {
        let order = TimeOrder {
            descending: true,
            fetch: 10,
        };

        let day = vec![file(0, 86_399, 8_640_000)];
        let matches = counts(&day, 86_400);

        let mut waves = Waves::new(
            order,
            day,
            (window(0, 86_400), Extent::Band),
            None,
            true,
            true,
        );

        let unchecked = waves.unchecked().unwrap().to_vec();
        waves.checked(unchecked, &matches);
        assert_eq!(wave(&mut waves), Some((1, (86_320, 86_400))));
        assert!(waves.next(&page(&[86_399])));
        assert_eq!(wave(&mut waves), Some((1, (86_080, 86_400))));
    }

    /// Files are pruned as the waves need them, newest first and a chunk at a time: the index
    /// reads stop once the counted rows fill a page, and a pruned file is never read.
    #[test]
    fn files_are_pruned_as_the_waves_reach_them() {
        let order = TimeOrder {
            descending: true,
            fetch: 50,
        };

        let mut waves = Waves::new(
            order,
            hourly(40, 10_000),
            (window(0, 4_000), Extent::Band),
            None,
            true,
            true,
        );

        // The first sixteen files: every other one holds 5 matching rows, too few for a page.
        let unchecked = waves.unchecked().unwrap().to_vec();
        assert_eq!(unchecked.len(), 16);
        assert_eq!(unchecked[0].time_range.end.0, 3_999);

        let kept = unchecked.into_iter().step_by(2).collect::<Vec<_>>();
        let matches = counts(&kept, 5);
        waves.checked(kept, &matches);

        // Eight kept files give 40 rows: the next files are pruned together.
        let unchecked = waves.unchecked().unwrap().to_vec();
        assert_eq!(
            unchecked.len(),
            24,
            "the files left after the first sixteen"
        );

        let matches = counts(&unchecked, 5);
        waves.checked(unchecked, &matches);
        assert!(waves.unchecked().is_none());

        // 8 kept files of the first chunk and 2 more hold a page of 50 rows.
        let (first, band) = waves.take().unwrap();
        assert_eq!((first.len(), band), (10, window(2_200, 4_000)));
        assert!(
            first[..8]
                .iter()
                .all(|file| file.time_range.end.0 % 200 == 199)
        );
    }

    /// A full page whose last row lies beyond the band, as rows not in files may, widens the band
    /// to it and adds the files reaching it, unless the index pruned them.
    #[test]
    fn a_page_ending_beyond_the_band_widens_it() {
        let order = TimeOrder {
            descending: true,
            fetch: 2,
        };

        let mut waves = Waves::new(
            order,
            hourly(20, 20_000),
            (window(0, 2_000), Extent::Band),
            None,
            true,
            false,
        );

        let unchecked = waves.unchecked().unwrap().to_vec();
        waves.checked(unchecked, &HashMap::new());
        assert_eq!(wave(&mut waves), Some((3, (1_750, 2_000))));

        assert!(waves.next(&page(&[1_950, 1_690])));
        assert!(
            waves.unchecked().is_none(),
            "the first chunk already checked it"
        );
        assert_eq!(wave(&mut waves), Some((4, (1_690, 2_000))));
        assert!(!waves.next(&page(&[1_950, 1_690])));

        let mut waves = Waves::new(
            order,
            hourly(20, 20_000),
            (window(0, 2_000), Extent::Band),
            None,
            true,
            false,
        );

        let unchecked = waves.unchecked().unwrap().to_vec();
        let kept = unchecked
            .into_iter()
            .filter(|file| file.time_range.end.0 != 1_699)
            .collect::<Vec<_>>();
        waves.checked(kept, &HashMap::new());
        assert_eq!(wave(&mut waves), Some((3, (1_750, 2_000))));

        // The file reaching 1 690 (1 600–1 699) was pruned: the band widens over the same files.
        assert!(waves.next(&page(&[1_950, 1_690])));
        assert_eq!(wave(&mut waves), Some((3, (1_690, 2_000))));
        assert!(!waves.next(&page(&[1_950, 1_700])));
        assert_eq!(wave(&mut waves), None);
    }

    /// Whole files are taken where the page's rows are found before they are read: a page they do not
    /// fill adds at least one file, and one they fill adds those that can still rank.
    #[test]
    fn whole_files_are_read_through_the_whole_window() {
        let order = TimeOrder {
            descending: true,
            fetch: 2,
        };

        let whole = (window(0, 1_000), Extent::WholeFiles);

        let mut waves = Waves::new(order, hourly(10, 20_000), whole, None, false, false);
        assert_eq!(wave(&mut waves), Some((3, (0, 1_000))));
        assert!(waves.next(&page(&[950, 650])));
        assert_eq!(wave(&mut waves), Some((4, (0, 1_000))));
        assert!(!waves.next(&page(&[950, 650])));

        // A page not filled asks for four times the rows, here of every file.
        let mut waves = Waves::new(order, hourly(10, 20_000), whole, None, false, false);
        assert_eq!(wave(&mut waves), Some((3, (0, 1_000))));
        assert!(waves.next(&page(&[950])));
        assert_eq!(wave(&mut waves), Some((10, (0, 1_000))));
        assert!(!waves.next(&page(&[950])));

        // One file is read once, whatever it gives.
        let day = vec![file(0, 999, 8_000_000)];
        let mut waves = Waves::new(order, day, whole, None, false, false);
        assert_eq!(wave(&mut waves), Some((1, (0, 1_000))));
        assert!(!waves.next(&page(&[10])));
    }

    fn counts(files: &[QueryFile], rows: u64) -> HashMap<String, u64> {
        files
            .iter()
            .map(|file| (file.object_key.clone(), rows))
            .collect()
    }
}
