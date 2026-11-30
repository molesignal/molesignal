// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! 用 Tantivy 归档回答计数与定位行：等值与子串过滤成立的行数（`count(*)`）、explorer 直方图
//! 每根柱子的行数、字段每个值的行数，以及等值条件命中的行落在文件的哪些页里。文件的每一行在
//! 归档里正好是一个文档，归档里数出的就是文件里的；没有可用归档、或归档答不出的文件，由调用方
//! 照常扫描。

use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    sync::Arc,
};

use domain::storage::QueryFile;
use futures::{StreamExt, stream};
use query_language::NumberRange;

use super::{IndexedAtom, TantivyPruner, index_source};
use crate::infra::{
    caching::TantivyResultKey,
    search::tantivy_index::{BarQuery, BarTally, IndexHandle, Matches},
};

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

    /// 每个文件里 `atoms` 中的整值原子（整值字段上的 `=`、`IN`，键值索引的词）各自的命中落在
    /// 哪些页，命中不超过 `max_rows` 行时还有这些行，见 [`IndexHandle::matching_pages`]；文件按
    /// `page_rows` 行一页。没有一个原子答得出的文件为 `None`。不足两页的文件不打开归档；裁剪时
    /// 已数出的行数说明每页都有命中的原子不再找，见 [`Self::hits_every_page`]。
    pub async fn matching_pages(
        &self,
        files: &[QueryFile],
        atoms: &[IndexedAtom],
        index_keys: &HashMap<String, String>,
        page_rows: usize,
        max_rows: usize,
    ) -> Vec<Option<Vec<(usize, Matches)>>> {
        self.each_archive(files, index_keys, |key, rows| async move {
            if page_rows == 0 || rows.div_ceil(page_rows as u64) < 2 {
                return None;
            }

            let mut wanted = Vec::new();

            for atom in atoms {
                let Some((field, values)) = atom.whole_value() else {
                    continue;
                };

                if !self
                    .hits_every_page(&key, field, values, rows, page_rows)
                    .await
                {
                    wanted.push((atom.atom, field.to_owned(), values.to_vec()));
                }
            }

            if wanted.is_empty() {
                return None;
            }

            let handle = self.handle_for_count(&key).await?;

            blocking_count(&key, handle, move |handle| {
                let mut found = Vec::with_capacity(wanted.len());

                for (atom, field, values) in wanted {
                    if let Some(matches) =
                        handle.matching_pages(&field, &values, rows, page_rows, max_rows)?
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

    /// 结果缓存里有 `values` 的每个值在归档 `index_object_key` 里的行数（裁剪时数出的）时，有
    /// `rows` 行的文件里没命中 `field` 的行是否不到一页：那样每页都有命中，找也跳不过一页。缺哪个
    /// 值的行数都不判断，打开归档去找。
    async fn hits_every_page(
        &self,
        index_object_key: &str,
        field: &str,
        values: &[String],
        rows: u64,
        page_rows: usize,
    ) -> bool {
        let Some(cache) = &self.result_cache else {
            return false;
        };

        let mut count = 0_u64;

        for value in values {
            let key = TantivyResultKey::new(index_object_key, field, value.as_str());

            let Some(found) = cache.get(&key).await else {
                return false;
            };

            count = count.saturating_add(found);
        }

        rows.saturating_sub(count) < page_rows as u64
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
