// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! 用 Tantivy 归档回答计数与定位行：等值与子串过滤成立的行数（`count(*)`）、explorer 直方图
//! 每根柱子的行数、字段每个值的行数，以及等值条件命中的行落在文件的哪些页里。文件的每一行在
//! 归档里正好是一个文档，归档里数出的就是文件里的；没有可用归档、或归档答不出的文件，由调用方
//! 照常扫描。

use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    ops::Range,
    sync::Arc,
};

use datafusion::physical_optimizer::pruning::MAX_IN_LIST_SIZE;
use domain::storage::QueryFile;
use futures::{StreamExt, stream};
use kernel::time::TimeRange;
use query_language::{NumberRange, Refuted, WhereTree, atom_bit};

use super::{IndexedAtom, TantivyPruner, index_source};
use crate::infra::{
    caching::TantivyResultKey,
    search::tantivy_index::{BarQuery, BarTally, IndexHandle, Matches, PageLookup},
};

/// 要找页的原子与它们所在的条件，见 [`TantivyPruner::matching_pages`]。
#[derive(Debug, Clone, Copy)]
pub struct PageSearch<'a> {
    /// Tantivy 能判断的原子；只找其中的整值原子。
    pub atoms: &'a [IndexedAtom],
    /// 原子所在的条件树。
    pub tree: &'a WhereTree,
    /// 查询的时间窗。
    pub window: TimeRange,
}

/// 同时计数的归档数。
const COUNT_CONCURRENCY: usize = 32;

/// 按值计数时一个段最多有的值；更多的字段（比如每行不同的 ID）交给扫描。
const MAX_COUNTED_VALUES: usize = 10_000;

impl TantivyPruner {
    /// 每个文件里 `terms`（`列 = '值'`）全部成立、`contains`（`列 ILIKE '%子串%'`）都出现的
    /// 行数，见 [`IndexHandle::count_exact`]。没有可用 Tantivy Artifact、归档打不开或答不出时为
    /// `None`，调用方照常扫描这些文件。
    pub async fn count_exact(
        &self,
        files: &[QueryFile],
        terms: &[(String, String)],
        contains: &[(String, String)],
        ranges: &[(String, NumberRange)],
        index_keys: &HashMap<String, String>,
    ) -> Vec<Option<u64>> {
        self.each_archive(files, index_keys, |key, _| async move {
            self.exact_count(&key, terms, contains, ranges).await
        })
        .await
    }

    /// 每个文件按 `query` 分柱的计数，见 [`IndexHandle::count_bars`]。没有可用 Tantivy
    /// Artifact、归档没有行时间快字段或答不出时为 `None`，调用方照常扫描这些文件。
    pub async fn count_bars(
        &self,
        files: &[QueryFile],
        query: &BarQuery,
        index_keys: &HashMap<String, String>,
    ) -> Vec<Option<BTreeMap<i64, BarTally>>> {
        self.each_archive(files, index_keys, |key, _| async move {
            let handle = self
                .resident_handle(&key, !query.contains.is_empty())
                .await?;

            let query = query.clone();

            blocking_count(&key, handle, move |handle| handle.count_bars(&query)).await
        })
        .await
    }

    /// 每个文件里 `search` 的整值原子在它的时间窗里的命中各自落在哪些页，命中不超过 `max_rows` 行
    /// 时还有这些行，见 [`IndexHandle::matching_pages`]；文件按 `page_rows` 行一页，文件按原子的
    /// 字段聚簇时命中成段。没有一个原子答得出的文件为 `None`。不足两页的文件不打开归档；裁剪时已
    /// 数出的行数说明找也跳不过一页的原子不再找，见 [`Self::known_matches`]。Parquet 的页统计已
    /// 跳过的页（见 [`stats_cover`]）里的原子只在命中少于页数时才找；聚簇字段上别的原子要和同一
    /// `OR` 里的原子按页合起来，按聚簇找。
    pub async fn matching_pages(
        &self,
        files: &[QueryFile],
        search: &PageSearch<'_>,
        index_keys: &HashMap<String, String>,
        page_rows: usize,
        max_rows: usize,
    ) -> Vec<Option<Vec<(usize, Matches)>>> {
        let PageSearch {
            atoms,
            tree,
            window,
        } = *search;

        // 按归档 key：文件按哪些字段聚簇，与要找命中的时间窗（文件整个在窗里时不必限定）。
        let facts: HashMap<String, (Vec<String>, Option<Range<i64>>)> = files
            .iter()
            .filter_map(|file| {
                let key = index_source::key_for(index_keys, file)?;

                let inside = window.start.0 <= file.time_range.start.0
                    && file.time_range.end.0 < window.end.0;

                let window = (!inside).then_some(window.start.0..window.end.0);

                Some((key.to_owned(), (file.clustering.fields.clone(), window)))
            })
            .collect();

        let facts = &facts;

        self.each_archive(files, index_keys, |key, rows| async move {
            if page_rows == 0 || rows.div_ceil(page_rows as u64) < 2 {
                return None;
            }

            let (clustering, window) = facts.get(&key).cloned().unwrap_or_default();
            let mut wanted = Vec::new();
            let by_stats = stats_cover(tree, atoms, &clustering);

            for atom in atoms {
                let Some((field, values)) = atom.whole_value() else {
                    continue;
                };

                let clustered = by_stats & atom_bit(atom.atom) == 0
                    && clustering.iter().any(|name| name == field);

                // 裁剪时数出的行数不打开归档就能说明：每页都有命中，或散在各页的命中不比页少。
                let known = self.known_matches(&key, field, values).await;

                let unpaid = known.is_some_and(|count| {
                    rows.saturating_sub(count) < page_rows as u64
                        || (!clustered && count >= rows.div_ceil(page_rows as u64))
                });

                if !unpaid {
                    wanted.push((atom.atom, field.to_owned(), values.to_vec(), clustered));
                }
            }

            if wanted.is_empty() {
                return None;
            }

            // A clustered atom in a file the window cuts reads the row and the time of each match:
            // one read of the fast fields in place of a run of small blocking reads. Inside the
            // window only the rows are read, and they take a few reads.
            let resident = window.is_some() && wanted.iter().any(|(.., clustered)| *clustered);

            let handle = match resident {
                true => self.resident_handle(&key, false).await?,
                false => self.handle_for_count(&key).await?,
            };

            blocking_count(&key, handle, move |handle| {
                let mut found = Vec::with_capacity(wanted.len());

                for (atom, field, values, clustered) in wanted {
                    let lookup = PageLookup {
                        field: &field,
                        values: &values,
                        window: window.clone(),
                        clustered,
                    };

                    if let Some(matches) =
                        handle.matching_pages(&lookup, rows, page_rows, max_rows)?
                    {
                        found.push((atom, matches));
                    }
                }

                Ok((!found.is_empty()).then_some(found))
            })
            .await
        })
        .await
    }

    /// 每个文件里 `column` 的每个值出现在几行，见 [`IndexHandle::count_values`]：只读词典，
    /// 调用方只交来整个落在时间窗里的文件。答不出的文件为 `None`。
    pub async fn count_values(
        &self,
        files: &[QueryFile],
        column: &str,
        index_keys: &HashMap<String, String>,
    ) -> Vec<Option<HashMap<String, u64>>> {
        self.each_archive(files, index_keys, |key, _| async move {
            let handle = self.handle_for_count(&key).await?;
            let column = column.to_owned();

            blocking_count(&key, handle, move |handle| {
                handle.count_values(&column, MAX_COUNTED_VALUES)
            })
            .await
        })
        .await
    }

    /// 计数要读的归档，各段快字段已读进内存；`dictionaries` 时词典也是，见
    /// [`IndexHandle::with_resident`]。
    async fn resident_handle(
        &self,
        index_object_key: &str,
        dictionaries: bool,
    ) -> Option<Arc<IndexHandle>> {
        let handle = self.handle_for_count(index_object_key).await?;

        match handle.with_resident(dictionaries).await {
            Ok(handle) => Some(Arc::new(handle)),
            Err(error) => {
                tracing::warn!(
                    archive = index_object_key,
                    %error,
                    "tantivy fast field read failed; scanning the file instead"
                );
                None
            }
        }
    }

    async fn exact_count(
        &self,
        index_object_key: &str,
        terms: &[(String, String)],
        contains: &[(String, String)],
        ranges: &[(String, NumberRange)],
    ) -> Option<u64> {
        // 按子串数行要走遍词典：先把词典整个读进来。
        let handle = match contains {
            [] => self.handle_for_count(index_object_key).await?,
            _ => self.resident_handle(index_object_key, true).await?,
        };

        // 整值字段上单个 term 的命中数就是 `count_term` 的结果，与裁剪共用缓存。
        let cache_key = match (terms, contains, ranges) {
            ([(field, term)], [], []) if handle.indexes_whole_values(field) => Some(
                TantivyResultKey::new(index_object_key, field.as_str(), term.as_str()),
            ),
            _ => None,
        };

        if let (Some(key), Some(cache)) = (cache_key.as_ref(), self.result_cache.as_ref())
            && let Some(count) = cache.get(key).await
        {
            return Some(count);
        }

        let (terms, contains, ranges) = (terms.to_vec(), contains.to_vec(), ranges.to_vec());

        let count = blocking_count(index_object_key, handle, move |handle| {
            Ok(handle
                .count_matching(&terms, &contains, &ranges)?
                .map(|count| count as u64))
        })
        .await?;

        if let (Some(key), Some(cache)) = (cache_key, self.result_cache.as_ref()) {
            cache.insert(key, count).await;
        }

        Some(count)
    }

    /// 结果缓存里 `values` 的各个值在归档 `index_object_key` 里的行数（裁剪时数出的）之和；缺哪个
    /// 值的行数都为 `None`。
    async fn known_matches(
        &self,
        index_object_key: &str,
        field: &str,
        values: &[String],
    ) -> Option<u64> {
        let cache = self.result_cache.as_ref()?;
        let mut count = 0_u64;

        for value in values {
            let key = TantivyResultKey::new(index_object_key, field, value.as_str());
            count = count.saturating_add(cache.get(&key).await?);
        }

        Some(count)
    }

    /// 计数要读的归档。打不开时记一条警告，调用方扫描该文件。
    async fn handle_for_count(&self, index_object_key: &str) -> Option<Arc<IndexHandle>> {
        match self.load_handle(index_object_key).await {
            Ok(handle) => handle,
            Err(error) => {
                tracing::warn!(
                    archive = index_object_key,
                    %error,
                    "tantivy archive load failed; scanning the file to count it"
                );
                None
            }
        }
    }

    /// 对 `files` 各自的 Tantivy Artifact 并发调用 `count(归档 key, 文件行数)`，结果与 `files`
    /// 一一对应；没有 Artifact 的文件为 `None`。
    async fn each_archive<T, Fut>(
        &self,
        files: &[QueryFile],
        index_keys: &HashMap<String, String>,
        count: impl Fn(String, u64) -> Fut,
    ) -> Vec<Option<T>>
    where
        Fut: Future<Output = Option<T>>,
    {
        // 流里放拥有所有权的 key：异步闭包借用 `files` 的元素会让 future 的 `Send` 推断失败。
        let keys: Vec<Option<(String, u64)>> = files
            .iter()
            .map(|file| {
                index_source::key_for(index_keys, file).map(|key| (key.to_owned(), file.rows))
            })
            .collect();

        // 计数只读每个归档的一小部分，同时读的归档比裁剪多。
        let mut counts = stream::iter(keys.into_iter().enumerate())
            .map(|(index, key)| {
                let counted = key.map(|(key, rows)| count(key, rows));

                async move {
                    let count = match counted {
                        Some(counted) => counted.await,
                        None => None,
                    };

                    (index, count)
                }
            })
            .buffer_unordered(COUNT_CONCURRENCY)
            .collect::<Vec<_>>()
            .await;

        counts.sort_unstable_by_key(|(index, _)| *index);
        counts.into_iter().map(|(_, count)| count).collect()
    }
}

/// 在 blocking 线程上跑 `count`：hot cache 未覆盖的读会同步等对象存储返回。出错时记一条
/// 警告并返回 `None`。
/// Parquet 的页统计能独自剔除的原子：顶层 `AND` 的一支里整值原子都在文件按它聚簇的字段上、
/// `IN` 不超过 DataFusion 展开的个数时，页的最小最大值就能跳过这一支不成立的页，`OR` 也一样；
/// 整值以外的原子归档也不按页找，两边都当作处处可能成立。
fn stats_cover(tree: &WhereTree, atoms: &[IndexedAtom], clustering: &[String]) -> Refuted {
    tree.covered_conjuncts(&|index| {
        atoms
            .iter()
            .find(|atom| atom.atom == index)
            .and_then(IndexedAtom::whole_value)
            .is_none_or(|(field, values)| {
                values.len() <= MAX_IN_LIST_SIZE && clustering.iter().any(|name| name == field)
            })
    })
}

async fn blocking_count<T: Send + 'static>(
    index_object_key: &str,
    handle: Arc<IndexHandle>,
    count: impl FnOnce(&IndexHandle) -> anyhow::Result<Option<T>> + Send + 'static,
) -> Option<T> {
    match tokio::task::spawn_blocking(move || count(&handle)).await {
        Ok(Ok(counted)) => counted,
        Ok(Err(error)) => {
            tracing::warn!(
                archive = index_object_key,
                %error,
                "tantivy count failed; scanning the file to count it"
            );
            None
        }
        Err(error) => {
            tracing::warn!(archive = index_object_key, %error, "tantivy count join failed");
            None
        }
    }
}
