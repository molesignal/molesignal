// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! 扫描时每个文件只读哪些行。文件按页分成单元，每个单元记下其中证明不成立的原子；条件树在一个
//! 单元里已不可能成立，这个单元就不读：
//!
//! - 整值原子：整值字段上的 `=`、`IN`，与 JSON 字段的键值。Tantivy 归档找出它在查询时间窗里的
//!   命中落在哪些页，没有命中的页里它不成立，见 [`IndexHandle::matching_pages`]。决定读不读的是
//!   命中落在几页，不是命中有几行：在按它的字段聚簇的文件里，要和同一 `OR` 里别的字段的原子按页
//!   合起来的原子，聚在少数几页里的命中再多，其余的页也不读；顶层 `AND` 的一支里整值原子都在聚簇
//!   字段上时由 Parquet 的页统计跳页，`OR` 也一样，其余情况都是命中比页少才找。
//! - `LIKE` 原子：ngram 字段上的 `LIKE`、`ILIKE`，字面量的五字节片段（较早写入的段是三元组）
//!   不全在一块的块过滤器里时它在这块里不成立，见 [`GramBlocks`]。
//!
//! 同一单元里两种证明合起来再交给条件树，所以 `OR` 的两支各由一种证明、或落在不同字段上，也能
//! 跳过单元：`trace_id = 'a' OR span_id = 'b'` 只读两者之一有命中的页。整值原子命中不多时还有
//! 它们的行，按条件树合起来（`AND` 取交集、`OR` 取并集）就是结果必在其中的行，读的行再缩小到
//! 它们自己。块与页的行数不同（较早写入的段）时，两种单元各自选出要读的行，再取两者都选中的。
//!
//! 条件照常在读出的行上执行，所以选中的行只要包含所有可能的结果即可。一个单元也跳不过的文件
//! 整个读：页都要读，按行号读省不下什么。
//!
//! [`GramBlocks`]: crate::infra::storage::filters::GramBlocks
//! [`IndexHandle::matching_pages`]: crate::infra::search::tantivy_index::IndexHandle::matching_pages

use std::collections::HashMap;

use datafusion::datasource::physical_plan::parquet::ParquetRowSelection;
use domain::storage::QueryFile;
use futures::{StreamExt, stream};
use kernel::time::TimeRange;
use parquet::arrow::arrow_reader::{RowSelection, RowSelector};
use query_language::{Refuted, WhereTree, atom_bit};

use super::{DataFusionEngine, tables::TableInput};
use crate::infra::{
    query::{
        catalog_source::CatalogQuerySource,
        scan::prune::{Pruning, filters::FilterTerms, refutations::Refutations},
        tantivy_pruner::{IndexedAtom, PageSearch, whole_value_mask},
    },
    search::tantivy_index::Matches,
    storage::filters::{FilterRef, Filters},
};

/// 同时读取的过滤器 Artifact 数。
const CONCURRENT_READS: usize = 16;

/// 结果必在其中的行不超过这么多时，读的行缩小到它们自己。
const MAX_SELECTED_ROWS: usize = 4096;

/// 一个文件按行序分成的单元：每单元 `rows` 行（最后一个可能不满），每个单元里证明不成立的原子。
#[derive(Debug, Clone, PartialEq)]
struct Units {
    rows: usize,
    refuted: Vec<Refuted>,
}

/// 归档对一个文件的回答：每页里证明不成立的整值原子，与结果必在其中的行（从小到大）。
#[derive(Debug, Clone, PartialEq)]
struct PageFindings {
    pages: Units,
    rows: Option<Vec<u64>>,
}

/// `files`（`table` 的一部分文件）里每个文件要读的行，按 object key：the rows stage of
/// `pruning`. Tantivy 能判断的原子里的整值原子按页、过滤器的 `LIKE` 原子按块证明不成立，条件树在
/// 其中已不可能成立的单元不读；前面各步已证明不成立的原子算在内，`window` 是查询的时间窗。一个
/// 单元也跳不过的文件不在结果里，整个读。
pub(super) async fn selections(
    engine: &DataFusionEngine,
    files: &[QueryFile],
    table: &TableInput,
    window: TimeRange,
    pruning: &Pruning,
) -> HashMap<String, ParquetRowSelection> {
    let (atoms, filter_terms) = (pruning.indexed(), pruning.filter_terms());
    let refutations = pruning.refutations();

    if !refutations.could_drop(whole_value_mask(atoms) | filter_terms.gram_mask()) {
        return HashMap::new();
    }

    let (mut pages, mut blocks) = futures::join!(
        page_findings(engine, files, table, window, atoms, refutations),
        block_units(engine, files, filter_terms, &table.filter_keys),
    );

    let tree = refutations.tree();

    files
        .iter()
        .filter_map(|file| {
            let known = refutations.of(file);

            let selection = file_selection(
                file.rows,
                pages.remove(&file.object_key),
                blocks.remove(&file.object_key),
                |refuted| tree.may_hold(known | refuted),
            )?;

            Some((file.object_key.clone(), ParquetRowSelection::new(selection)))
        })
        .collect()
}

/// 每个能从归档找出整值原子在 `window` 里的命中的页的文件，归档的回答，按 object key。
async fn page_findings(
    engine: &DataFusionEngine,
    files: &[QueryFile],
    table: &TableInput,
    window: TimeRange,
    atoms: &[IndexedAtom],
    refutations: &Refutations,
) -> HashMap<String, PageFindings> {
    let Some(pruner) = &engine.tantivy_pruner else {
        return HashMap::new();
    };

    if whole_value_mask(atoms) == 0 {
        return HashMap::new();
    }

    let search = PageSearch {
        atoms,
        tree: refutations.tree(),
        window,
    };

    let found = pruner
        .matching_pages(
            files,
            &search,
            &table.index_keys,
            table.page_rows,
            MAX_SELECTED_ROWS,
        )
        .await;

    files
        .iter()
        .zip(found)
        .filter_map(|(file, found)| {
            let findings = findings(
                refutations.tree(),
                refutations.of(file),
                table.page_rows,
                &found?,
            );

            Some((file.object_key.clone(), findings))
        })
        .collect()
}

/// 每页 `page_rows` 行的文件里各整值原子的命中 `found` 说明的：没有命中的页里它不成立；各原子
/// 命中的行按 `tree` 合起来是结果必在其中的行，`known`（文件里已证明不成立的原子）没有一行满足。
/// 合出的行太多，或有一支不知道命中的行时，没有这些行。
fn findings(
    tree: &WhereTree,
    known: Refuted,
    page_rows: usize,
    found: &[(usize, Matches)],
) -> PageFindings {
    let pages = found.first().map_or(0, |(_, matches)| matches.pages.len());
    let mut refuted = vec![0; pages];

    for (atom, matches) in found {
        for (page, refuted) in refuted.iter_mut().enumerate() {
            if !matches.pages.contains(page) {
                *refuted |= atom_bit(*atom);
            }
        }
    }

    let leaf = |atom: usize| -> Option<Vec<u64>> {
        if known & atom_bit(atom) != 0 {
            return Some(Vec::new());
        }

        let (_, matches) = found.iter().find(|(found, _)| *found == atom)?;
        matches.rows.clone()
    };

    let rows = tree
        .fold(&leaf, &intersection, &union)
        .filter(|rows| rows.len() <= MAX_SELECTED_ROWS);

    PageFindings {
        pages: Units {
            rows: page_rows,
            refuted,
        },
        rows,
    }
}

/// 两列从小到大的行里都有的。
fn intersection(left: Vec<u64>, right: Vec<u64>) -> Vec<u64> {
    let mut both = Vec::with_capacity(left.len().min(right.len()));
    let mut right = right.into_iter().peekable();

    for row in left {
        while right.next_if(|other| *other < row).is_some() {}

        if right.next_if_eq(&row).is_some() {
            both.push(row);
        }
    }

    both
}

/// 两列从小到大的行合成一列，相同的只留一个。
fn union(left: Vec<u64>, right: Vec<u64>) -> Vec<u64> {
    let mut all = Vec::with_capacity(left.len() + right.len());
    let (mut left, mut right) = (left.into_iter().peekable(), right.into_iter().peekable());

    loop {
        let row = match (left.peek().copied(), right.peek().copied()) {
            (Some(l), Some(r)) if l <= r => left.next(),
            (_, Some(_)) => right.next(),
            (Some(_), None) => left.next(),
            (None, None) => break,
        };

        if let Some(row) = row
            && all.last() != Some(&row)
        {
            all.push(row);
        }
    }

    all
}

/// 每个文件里块过滤器证明不成立的 `LIKE` 原子，按 object key。块过滤器在段索引包的过滤器节里
/// （`filter_keys` 按段 id）；没有或读不出的文件不在结果里。
async fn block_units(
    engine: &DataFusionEngine,
    files: &[QueryFile],
    terms: &FilterTerms,
    filter_keys: &HashMap<String, FilterRef>,
) -> HashMap<String, Units> {
    let Some(source) = &engine.catalog_source else {
        return HashMap::new();
    };

    if filter_keys.is_empty() || terms.gram_mask() == 0 {
        return HashMap::new();
    }

    // 流里放拥有所有权的值：异步闭包借用 `files` 的元素会让 future 的 `Send` 推断失败。
    let keyed = files
        .iter()
        .filter_map(|file| {
            let key = filter_keys.get(file.id.as_str())?.clone();
            Some((key, file.id.to_string(), file.object_key.clone()))
        })
        .collect::<Vec<_>>();

    stream::iter(keyed)
        .map(|(key, segment, object_key)| async move {
            let filters = match source.partition_blooms(&key).await {
                Ok(filters) => filters?,
                Err(error) => {
                    tracing::warn!(object_key = key.key, %error, "block filters unreadable");
                    return None;
                }
            };

            let units = refuted_blocks(source, &key.key, &filters, &segment, terms).await?;

            Some((object_key, units))
        })
        .buffer_unordered(CONCURRENT_READS)
        .filter_map(std::future::ready)
        .collect()
        .await
}

/// For each block of `segment`, the atoms of `terms` that its block filters prove false;
/// bit-sliced filters are read from the filter object at `key`. `None` when no `LIKE` field has
/// block filters; a field whose blocks differ from the first one found proves nothing.
async fn refuted_blocks(
    source: &CatalogQuerySource,
    key: &str,
    filters: &Filters,
    segment: &str,
    terms: &FilterTerms,
) -> Option<Units> {
    let mut found: Option<Units> = None;

    for (atom, field, grams) in terms.gram_atoms() {
        let Some(blocks) = filters.gram_blocks(field, segment) else {
            continue;
        };

        let units = found.get_or_insert_with(|| Units {
            rows: blocks.rows(),
            refuted: vec![0; blocks.len()],
        });

        if units.rows != blocks.rows() || units.refuted.len() != blocks.len() {
            continue;
        }

        let ranges = blocks.ranges(grams);

        let read = match ranges.is_empty() {
            true => Vec::new(),
            false => match source.read_ranges(key, &ranges).await {
                Ok(read) => read,
                Err(error) => {
                    tracing::warn!(object_key = key, %error, "block filters unreadable");
                    continue;
                }
            },
        };

        let Some(holds) = blocks.may_hold(grams, &read) else {
            continue;
        };

        for (refuted, holds) in units.refuted.iter_mut().zip(holds) {
            if !holds {
                *refuted |= atom_bit(atom);
            }
        }
    }

    found
}

/// `files` 要读的行数：有选择的文件只算选中的行。
pub(super) fn rows_to_read(
    files: &[QueryFile],
    selections: &HashMap<String, ParquetRowSelection>,
) -> u64 {
    files
        .iter()
        .map(|file| match selections.get(&file.object_key) {
            Some(selection) => selection.selection().row_count() as u64,
            None => file.rows,
        })
        .sum()
}

/// 有 `file_rows` 行的文件要读的行：页与块的行数相同时两者的证明按单元合起来，否则各自选出
/// 再取交集。`holds` 对一个单元证明不成立的原子说条件树仍可能成立。两者都跳不过一个单元时为
/// `None`。
fn file_selection(
    file_rows: u64,
    pages: Option<PageFindings>,
    blocks: Option<Units>,
    holds: impl Fn(Refuted) -> bool,
) -> Option<RowSelection> {
    let (pages, rows) = match pages {
        Some(findings) => (Some(findings.pages), findings.rows),
        None => (None, None),
    };

    let rows = rows.as_deref();

    let selections = match (pages, blocks) {
        (Some(mut pages), Some(blocks))
            if pages.rows == blocks.rows && pages.refuted.len() == blocks.refuted.len() =>
        {
            for (page, block) in pages.refuted.iter_mut().zip(&blocks.refuted) {
                *page |= block;
            }

            vec![unit_selection(file_rows, &pages, rows, &holds)]
        }
        (pages, blocks) => vec![
            pages.and_then(|pages| unit_selection(file_rows, &pages, rows, &holds)),
            blocks.and_then(|blocks| unit_selection(file_rows, &blocks, None, &holds)),
        ],
    };

    selections
        .into_iter()
        .flatten()
        .reduce(|left, right| left.intersection(&right))
}

/// 有 `file_rows` 行的文件里，`holds` 对 `units` 证明不成立的原子说条件树仍可能成立、且有
/// `rows`（结果必在其中的行，从小到大）的行的单元；有 `rows` 时只读这些行。一个单元也跳不过、
/// 单元数与文件的行数对不上、或 `rows` 超出文件时为 `None`。
fn unit_selection(
    file_rows: u64,
    units: &Units,
    rows: Option<&[u64]>,
    holds: &impl Fn(Refuted) -> bool,
) -> Option<RowSelection> {
    let file_rows = usize::try_from(file_rows).ok()?;

    if units.rows == 0 || units.refuted.len() != file_rows.div_ceil(units.rows) {
        return None;
    }

    // 有 `rows` 时，没有一行在里面的单元也不读。
    let mut touched = vec![rows.is_none(); units.refuted.len()];

    for row in rows.unwrap_or_default() {
        *touched.get_mut(usize::try_from(*row).ok()? / units.rows)? = true;
    }

    let mut selectors: Vec<RowSelector> = Vec::new();
    let mut skipped = false;

    for (unit, refuted) in units.refuted.iter().enumerate() {
        let count = units.rows.min(file_rows - unit * units.rows);
        let skip = !touched[unit] || !holds(*refuted);

        skipped |= skip;

        match selectors.last_mut() {
            Some(last) if last.skip == skip => last.row_count += count,
            _ if skip => selectors.push(RowSelector::skip(count)),
            _ => selectors.push(RowSelector::select(count)),
        }
    }

    if !skipped {
        return None;
    }

    let selection = RowSelection::from(selectors);

    match rows {
        Some(rows) => Some(selection.intersection(&row_selection(rows, file_rows as u64)?)),
        None => Some(selection),
    }
}

/// 有 `file_rows` 行的文件里只选 `rows` 这些行（从小到大）。行号超出文件时为 `None`。
pub(super) fn row_selection(rows: &[u64], file_rows: u64) -> Option<RowSelection> {
    if rows.last().is_some_and(|last| *last >= file_rows) {
        return None;
    }

    let mut selectors = Vec::new();
    let mut next = 0_u64;

    for row in rows {
        if *row < next {
            continue;
        }

        if *row > next {
            selectors.push(RowSelector::skip(usize::try_from(row - next).ok()?));
        }

        selectors.push(RowSelector::select(1));
        next = row + 1;
    }

    if file_rows > next {
        selectors.push(RowSelector::skip(usize::try_from(file_rows - next).ok()?));
    }

    Some(RowSelection::from(selectors))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infra::search::tantivy_index::PageBits;

    fn rows_of(selection: &RowSelection) -> Vec<(bool, usize)> {
        selection
            .iter()
            .map(|selector| (selector.skip, selector.row_count))
            .collect()
    }

    fn units(rows: usize, refuted: &[Refuted]) -> Units {
        Units {
            rows,
            refuted: refuted.to_vec(),
        }
    }

    /// 一个有命中落在 `pages` 这几页（共 `of` 页）、命中的行是 `rows` 的整值原子。
    fn matches(pages: &[usize], of: usize, rows: Option<&[u64]>) -> Matches {
        let mut bits = PageBits::new(of);

        for page in pages {
            bits.insert(*page);
        }

        Matches {
            pages: bits,
            rows: rows.map(<[u64]>::to_vec),
        }
    }

    fn tree(condition: &str) -> WhereTree {
        WhereTree::parse(&format!("SELECT * FROM t WHERE {condition}"))
    }

    #[test]
    fn a_selection_covers_every_row_and_picks_the_matches() {
        let selection = row_selection(&[2, 3, 7], 10).unwrap();

        assert_eq!(
            rows_of(&selection),
            vec![(true, 2), (false, 2), (true, 3), (false, 1), (true, 2)]
        );
        assert_eq!(selection.row_count(), 3);
    }

    #[test]
    fn rows_past_the_end_give_no_selection() {
        assert!(row_selection(&[10], 10).is_none());
        assert_eq!(rows_of(&row_selection(&[], 4).unwrap()), vec![(true, 4)]);
    }

    /// 五块里第 0、2、3 块证明了原子 0 不成立：只读第 1 块与最后不满的一块。
    #[test]
    fn only_the_units_where_the_condition_may_hold_are_read() {
        let holds = |refuted: Refuted| refuted == 0;

        let selection = unit_selection(43, &units(10, &[1, 0, 1, 1, 0]), None, &holds).unwrap();

        assert_eq!(
            rows_of(&selection),
            vec![(true, 10), (false, 10), (true, 20), (false, 3)]
        );
        assert_eq!(selection.row_count(), 13);
    }

    #[test]
    fn units_that_all_may_hold_or_do_not_fit_the_file_give_no_selection() {
        let holds = |refuted: Refuted| refuted == 0;

        assert!(unit_selection(30, &units(10, &[0, 0, 0]), None, &holds).is_none());
        assert!(unit_selection(31, &units(10, &[1, 0, 0]), None, &holds).is_none());
        assert!(unit_selection(30, &units(0, &[]), None, &holds).is_none());

        let none = unit_selection(25, &units(10, &[1, 1, 1]), None, &holds).unwrap();
        assert_eq!(rows_of(&none), vec![(true, 25)]);
    }

    /// 结果必在第 3、24 行里：只读这两行，第 1 个单元连同其中证明不了什么的行都不读；行都在
    /// 每一个单元里时一个单元也跳不过，整个读。
    #[test]
    fn rows_narrow_the_units_to_themselves() {
        let holds = |refuted: Refuted| refuted == 0;
        let open = units(10, &[0, 0, 0]);

        let selection = unit_selection(30, &open, Some(&[3, 24]), &holds).unwrap();

        assert_eq!(
            rows_of(&selection),
            vec![(true, 3), (false, 1), (true, 20), (false, 1), (true, 5)]
        );
        assert!(unit_selection(30, &open, Some(&[3, 14, 24]), &holds).is_none());
        assert!(unit_selection(30, &open, Some(&[30]), &holds).is_none());
    }

    /// `a OR b`：`a` 只在第 0 页有命中、`b` 在第 0、2 页，两支都不成立的第 1、3 页不读；命中的行
    /// 合起来是两支的并集。`AND` 时命中的行取交集。
    #[test]
    fn the_pages_and_rows_of_the_atoms_combine_along_the_tree() {
        let found = [
            (0, matches(&[0], 4, Some(&[1, 5]))),
            (1, matches(&[0, 2], 4, Some(&[5, 21]))),
        ];

        let either = findings(&tree("a = 'x' OR b = 'y'"), 0, 10, &found);

        assert_eq!(either.pages, units(10, &[0, 3, 1, 3]));
        assert_eq!(either.rows, Some(vec![1, 5, 21]));

        let both = findings(&tree("a = 'x' AND b = 'y'"), 0, 10, &found);
        assert_eq!(both.rows, Some(vec![5]));

        // 一支已证明不成立时没有一行满足它；另一支不知道命中的行时合不出。
        let known = findings(&tree("a = 'x' OR b = 'y'"), atom_bit(0), 10, &found);
        assert_eq!(known.rows, Some(vec![5, 21]));

        let unlisted = [found[0].clone(), (1, matches(&[0, 2], 4, None))];
        let unknown = findings(&tree("a = 'x' OR b = 'y'"), 0, 10, &unlisted);
        assert_eq!(unknown.rows, None);

        let partial = findings(&tree("a = 'x' AND b = 'y'"), 0, 10, &unlisted);
        assert_eq!(partial.rows, Some(vec![1, 5]));
    }

    /// `a OR b` 的 `a` 由页、`b` 由块证明：两种单元一样大时合起来才能跳过两支都不成立的单元；
    /// 不一样大时各自都跳不过，整个读。
    #[test]
    fn page_and_block_proofs_combine_in_a_unit_of_the_same_rows() {
        let tree = tree("a = 'x' OR b LIKE '%y%'");
        let holds = |refuted: Refuted| tree.may_hold(refuted);

        let pages = PageFindings {
            pages: units(10, &[0, 1, 1]),
            rows: None,
        };

        let selection =
            file_selection(30, Some(pages.clone()), Some(units(10, &[2, 0, 2])), holds).unwrap();

        assert_eq!(rows_of(&selection), vec![(false, 20), (true, 10)]);
        assert!(file_selection(30, Some(pages), Some(units(15, &[2, 0])), holds).is_none());
    }

    #[test]
    fn rows_merge_in_order() {
        assert_eq!(intersection(vec![1, 3, 5, 7], vec![3, 4, 7, 9]), vec![3, 7]);
        assert_eq!(union(vec![1, 3, 5], vec![2, 3, 9]), vec![1, 2, 3, 5, 9]);
        assert_eq!(union(Vec::new(), vec![4]), vec![4]);
    }
}
