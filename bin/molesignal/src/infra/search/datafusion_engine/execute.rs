// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Physical-file execution for the DataFusion query engine.

use std::{collections::HashMap, sync::Arc, time::Instant};

use arrow::{
    array::RecordBatch,
    datatypes::{DataType, Schema as ArrowSchema, SchemaRef, TimeUnit},
};
use datafusion::{execution::object_store::ObjectStoreUrl, prelude::DataFrame};
use domain::{
    query::{QueryRequest, QueryResult, StreamHint},
    storage::DatasetTypeId,
};
use kernel::{Error, Result};
use query_language::{WhereTree, extract_referenced_tables, parse_sample_hint};

use super::{
    DataFusionEngine,
    blooms::{self, FilterTerms},
    counts::Counted,
    dataset,
    functions::{register_query_udfs, validate_match_text_fields},
    paging::{self, Page},
    resolve_stream_type,
    selection::{rows_to_read, selections},
    shards,
    tables::{TableInput, collect_planned, page_rows, plan_error, stream_planned},
    waves::time_order,
};
use crate::infra::{
    query::{
        arrow_json::batches_to_json,
        batches::QueryBatches,
        catalog_source::StreamSnapshotSelection,
        current_views,
        planner::ensure_stream_in_org,
        refutations::Refutations,
        scan_limit::ensure_within_scan_limit,
        skip_pruner,
        stats::{self, Path, Stage},
        tantivy_pruner::{self, indexed_atoms, rewrite_match_calls},
    },
    storage::{org_scoped_store::scoped_to_org, parquet::reader::ParquetReader},
};

/// A query planned and its files chosen, its rows either read already or about to be.
struct Planned {
    rows: Rows,
    scanned_rows: u64,
    started: Instant,
}

enum Rows {
    /// Read while planning: a page read in time order, a count answered partly from the index.
    Collected(SchemaRef, Vec<RecordBatch>),
    /// The statement to execute, and the rows the caller allows.
    Pending(DataFrame, Option<usize>),
}

/// Runs the query and answers with JSON rows.
pub(super) async fn run(
    engine: &DataFusionEngine,
    req: QueryRequest,
    primary_dataset: Option<DatasetTypeId>,
) -> Result<QueryResult> {
    let planned = plan(engine, req, primary_dataset).await?;

    let batches = match planned.rows {
        Rows::Collected(_, batches) => batches,
        Rows::Pending(dataframe, limit) => collect_planned(dataframe, limit).await?.1,
    };

    let (columns, rows) = batches_to_json(&batches);

    Ok(QueryResult {
        columns,
        rows,
        scanned_rows: planned.scanned_rows,
        took_ms: planned.started.elapsed().as_millis() as u64,
        federation: None,
    })
}

/// Runs the query and answers with its record batches as they are produced.
pub(super) async fn run_batches(
    engine: &DataFusionEngine,
    req: QueryRequest,
) -> Result<QueryBatches> {
    let planned = plan(engine, req, None).await?;

    match planned.rows {
        Rows::Collected(schema, batches) => Ok(QueryBatches::collected(
            schema,
            batches,
            planned.scanned_rows,
        )),
        Rows::Pending(dataframe, limit) => {
            let (schema, batches) = stream_planned(dataframe, limit).await?;

            Ok(QueryBatches {
                schema,
                batches,
                scanned_rows: planned.scanned_rows,
            })
        }
    }
}

async fn plan(
    engine: &DataFusionEngine,
    req: QueryRequest,
    primary_dataset: Option<DatasetTypeId>,
) -> Result<Planned> {
    let started = Instant::now();
    let stats = stats::current();

    let StreamHint { name, stream_type } = req.stream.clone().ok_or_else(|| {
        Error::invalid("query.stream hint is required; caller must name the target table")
    })?;

    // 提示写成当前版本视图的名字，说的就是视图所属的流。
    let name = current_views::base_stream(&name).map_or(name, str::to_string);

    // Each table's definition, read once: the check that the caller may query it returns it.
    let mut stream_definitions = Vec::with_capacity(1);

    stream_definitions.push(match &engine.streams {
        Some(streams) => Some(
            ensure_stream_in_org(
                streams.as_ref(),
                &req.org_id,
                &name,
                stream_type,
                req.time_range,
            )
            .await?,
        ),
        None => None,
    });

    let (sample_cap, statement) = parse_sample_hint(&req.statement);

    validate_match_text_fields(
        engine.streams.as_deref(),
        &req,
        &name,
        stream_type,
        &statement,
    )
    .await?;

    let rewritten_sql = rewrite_match_calls(&statement);

    // 读当前版本视图的流不能按语句剪文件：不匹配的行可能是某个实体的最新版本，而它的旧版本匹配。
    let views = current_views::mentioned(&rewritten_sql);
    let viewed = views.iter().any(|view| view.base() == name);

    // 数据文件只能从请求组织自己的对象前缀读取，即使 Catalog 返回了越界的 key。
    let store = scoped_to_org(engine.object_store.clone(), &req.org_id);
    let reader = ParquetReader::new(store.clone());
    let ctx =
        crate::infra::query::analyzer::query_session(engine.max_result_rows, engine.parallelism);
    let object_store_url = ObjectStoreUrl::parse("molesignal://query")
        .map_err(|error| Error::internal(format!("object store URL: {error}")))?;
    ctx.runtime_env()
        .register_object_store(object_store_url.as_ref(), store.clone());
    ctx.register_udaf(crate::infra::query::udafs::approx_topk_udf());
    register_query_udfs(engine, &req, &rewritten_sql, &ctx).await?;

    let mut tables = vec![(name.clone(), stream_type, primary_dataset)];

    if let Some(streams) = &engine.streams {
        for reference in extract_referenced_tables(&rewritten_sql).unwrap_or_default() {
            // 当前版本视图读它所属的流。
            let table: &str =
                current_views::base_stream(&reference.name).unwrap_or(reference.name.as_str());

            if table == name || tables.iter().any(|(known, ..)| known == table) {
                continue;
            }

            if let Some(stream_type) =
                resolve_stream_type(streams.as_ref(), &req.org_id, table).await
            {
                let definition = ensure_stream_in_org(
                    streams.as_ref(),
                    &req.org_id,
                    table,
                    stream_type,
                    req.time_range,
                )
                .await?;

                tables.push((table.to_string(), stream_type, None));
                stream_definitions.push(Some(definition));
            }
        }
    }

    // 只数行数的语句与 explorer 直方图：能用 Catalog 行数或 Tantivy 索引回答的文件不读数据。
    let mut counted = (sample_cap.is_none() && tables.len() == 1 && !viewed)
        .then(|| {
            Counted::plan(
                engine,
                &req,
                &rewritten_sql,
                &name,
                stream_definitions[0].as_ref(),
            )
        })
        .flatten();

    let mut catalog_snapshots = std::iter::repeat_with(|| None)
        .take(tables.len())
        .collect::<Vec<_>>();

    if let Some(source) = &engine.catalog_source
        && stream_definitions.iter().all(Option::is_some)
    {
        let selections = tables
            .iter()
            .zip(&stream_definitions)
            .map(|((_, stream_type, selected_dataset), definition)| {
                let dataset_types = match selected_dataset.clone() {
                    Some(dataset_type) => vec![dataset_type],
                    None => domain::storage::logical_query_dataset_types(*stream_type)?,
                };

                Ok(StreamSnapshotSelection::new(
                    definition.clone().expect("all definitions checked above"),
                    dataset_types,
                ))
            })
            .collect::<Result<Vec<_>>>()?;

        catalog_snapshots = source
            .snapshot_streams(&selections, req.time_range)
            .await?
            .into_iter()
            .map(Some)
            .collect();
    }

    let mut scanned_rows = 0_u64;
    let mut main_table = None;

    // 剪枝的每一步证明条件树里自己看得懂的原子不成立，按文件累积，见 [`Refutations`]。
    let tree = match viewed {
        true => WhereTree::default(),
        false => WhereTree::parse(&rewritten_sql),
    };

    let definition = stream_definitions[0].as_ref();
    let shard_atoms = shards::Atoms::new(&tree);
    let filter_terms = FilterTerms::new(definition, &tree);
    let skip_atoms =
        definition.map(|definition| skip_pruner::Atoms::new(&tree, &definition.schema));
    let tantivy_atoms =
        definition.map_or_else(Vec::new, |definition| indexed_atoms(&tree, definition));

    let mut refutations = Refutations::new(tree);

    // 每一步能证明的原子都不成立也剔除不了文件时，哪一步都不必做。
    let prunable = refutations.could_drop(
        shard_atoms.mask()
            | filter_terms.mask()
            | skip_atoms.as_ref().map_or(0, skip_pruner::Atoms::mask)
            | tantivy_pruner::mask(&tantivy_atoms),
    );

    let tantivy_atoms = match prunable {
        true => tantivy_atoms,
        false => Vec::new(),
    };

    // 单表、不抽样、不由索引计数的语句先不剪枝：按时间取一页时只剪要读的文件，否则规划后
    // 一次剪完。
    let defer = tables.len() == 1 && sample_cap.is_none() && counted.is_none();

    for (index, (table_name, stream_type, selected_dataset)) in tables.iter().enumerate() {
        let stream_definition = stream_definitions[index].clone();

        let loaded = if let Some(snapshot) = catalog_snapshots[index].take() {
            dataset::LoadedDataset::from_catalog_snapshot(snapshot)
        } else {
            dataset::load(
                &engine.files,
                engine.catalog_source.as_ref(),
                &engine.explicit_tantivy_indexes,
                &engine.explicit_minute_count_keys,
                stream_definition.as_ref(),
                dataset::DatasetLoadSelection {
                    organization_id: &req.org_id,
                    stream_name: table_name,
                    stream_type: *stream_type,
                    dataset_type: selected_dataset.clone(),
                    time_range: req.time_range,
                },
            )
            .await?
        };

        loaded.ensure_owned_by(&req.org_id)?;
        let mut files = loaded.files;
        let tantivy_indexes = loaded.tantivy_indexes;
        let buffered_batches = loaded.buffered_batches;
        let main_stats = stats.as_deref().filter(|_| table_name == &name);
        stats::files(main_stats, Stage::Candidates, &files);

        // 分片、文件级过滤器与文件统计先排除不可能命中的文件，再打开其余文件的索引。
        if table_name == &name && prunable {
            files = refutations.retain(files, |file| shard_atoms.refuted(file));

            files = blooms::prune(
                engine,
                files,
                &filter_terms,
                &mut refutations,
                &loaded.bloom_keys,
                &loaded.filter_keys,
            )
            .await;

            if let Some(skip_atoms) = &skip_atoms {
                files = refutations.retain(files, |file| skip_atoms.refuted(file));
            }
        }

        stats::files(main_stats, Stage::AfterFilters, &files);

        if !tantivy_atoms.is_empty()
            && !defer
            && table_name == &name
            && let Some(pruner) = &engine.tantivy_pruner
        {
            files = pruner
                .prune_counting(files, &tantivy_atoms, &mut refutations, &tantivy_indexes)
                .await
                .map_err(|error| Error::internal(format!("tantivy prune: {error}")))?
                .files;
            stats::files(main_stats, Stage::AfterIndex, &files);
        }

        if let Some(counted) = counted.as_mut()
            && table_name == &name
        {
            let before = files.len();
            files = counted
                .take(engine, files, &tantivy_indexes, &loaded.minute_count_keys)
                .await;
            stats::path(main_stats, Path::Counted, before - files.len());
        }

        if let Some(cap) = sample_cap
            && table_name == &name
        {
            let mut candidate_rows = 0_u64;

            files.retain(|file| {
                if candidate_rows >= cap {
                    return false;
                }

                candidate_rows = candidate_rows.saturating_add(file.rows);
                true
            });
        }

        scanned_rows = scanned_rows
            .saturating_add(files.iter().map(|file| file.rows).sum::<u64>())
            .saturating_add(
                buffered_batches
                    .iter()
                    .map(|batch| batch.num_rows() as u64)
                    .sum::<u64>(),
            );

        let schema: Arc<ArrowSchema> = match stream_definition {
            Some(definition) => {
                let definition = selected_dataset
                    .as_ref()
                    .map(|dataset_type| {
                        crate::infra::intake::physical_schema::project(&definition, dataset_type)
                    })
                    .unwrap_or(definition);

                crate::infra::storage::arrow_schema::to_arrow(&definition.schema)
            }
            None => match files.first() {
                Some(file) => {
                    reader
                        .schema_from_store(store.clone(), &file.object_key, file.size_bytes)
                        .await?
                }
                None => buffered_batches
                    .first()
                    .map(|batch| batch.schema())
                    .unwrap_or_else(|| {
                        Arc::new(ArrowSchema::new(vec![arrow::datatypes::Field::new(
                            "_timestamp",
                            DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into())),
                            false,
                        )]))
                    }),
            },
        };

        let page_rows = page_rows(stream_definitions[index].as_ref(), &schema);

        let table = TableInput {
            name: table_name.clone(),
            schema,
            files,
            buffered: buffered_batches,
            dataset: selected_dataset.clone(),
            index_keys: tantivy_indexes,
            filter_keys: loaded.filter_keys,
            minute_keys: loaded.minute_count_keys,
            selections: HashMap::new(),
            page_rows,
            views: views
                .iter()
                .filter(|view| view.base() == table_name.as_str())
                .copied()
                .collect(),
        };

        table.register(
            &ctx,
            engine,
            (&table.files, &table.selections),
            &object_store_url,
            req.time_range,
        )?;

        if table_name == &name {
            main_table = Some(table);
        }
    }

    let planned = left_to_read(counted.as_ref(), &rewritten_sql);
    let mut dataframe = ctx.sql(planned).await.map_err(plan_error(planned))?;

    let order = (tables.len() == 1 && sample_cap.is_none() && counted.is_none() && !viewed)
        .then(|| time_order(dataframe.logical_plan()))
        .flatten();

    let rows = match (order, main_table) {
        (Some(order), Some(table)) if paging::applies(&table) => {
            stats::path(stats.as_deref(), Path::Paging, table.files.len());

            let page = Page {
                engine,
                ctx: &ctx,
                object_store_url: &object_store_url,
                store: &store,
                definition,
                time_range: req.time_range,
                limit: req.limit,
                sql: &rewritten_sql,
                atoms: if defer { &tantivy_atoms } else { &[] },
                refutations: &mut refutations,
                indexed: &tantivy_atoms,
                filter_terms: &filter_terms,
            };

            let schema = dataframe.schema().inner().clone();
            let (batches, scanned) = paging::read(page, order, table).await?;
            scanned_rows = scanned;
            Rows::Collected(schema, batches)
        }
        (_, main) => {
            // 剪枝推迟到这里的文件一次剪完；整值原子没有命中的页、`LIKE` 不可能成立的块里条件树
            // 不可能成立时，这些页与块不读。文件或要读的行变了，主表重新注册、语句重新规划。
            if let Some(mut table) = main {
                let all = table.files.iter().map(|file| file.rows).sum::<u64>();
                let before = table.files.len();

                if defer
                    && !tantivy_atoms.is_empty()
                    && let Some(pruner) = &engine.tantivy_pruner
                {
                    table.files = pruner
                        .prune_counting(
                            std::mem::take(&mut table.files),
                            &tantivy_atoms,
                            &mut refutations,
                            &table.index_keys,
                        )
                        .await
                        .map_err(|error| Error::internal(format!("tantivy prune: {error}")))?
                        .files;
                    stats::files(stats.as_deref(), Stage::AfterIndex, &table.files);
                }

                table.selections = selections(
                    engine,
                    &table.files,
                    &table,
                    req.time_range,
                    &tantivy_atoms,
                    &filter_terms,
                    &refutations,
                )
                .await;

                if table.files.len() != before || !table.selections.is_empty() {
                    scanned_rows = scanned_rows
                        .saturating_sub(all)
                        .saturating_add(rows_to_read(&table.files, &table.selections));
                }

                if let Some(counted) = counted.as_mut() {
                    ensure_within_scan_limit(scanned_rows, engine.max_scan_rows)?;

                    table.files = counted
                        .scan(
                            &store,
                            engine.parquet_metadata.as_ref(),
                            std::mem::take(&mut table.files),
                            &table.selections,
                            ctx.copied_config().target_partitions(),
                        )
                        .await?;
                }

                stats::files(stats.as_deref(), Stage::ToRead, &table.files);

                if table.files.len() != before || !table.selections.is_empty() {
                    let planned = left_to_read(counted.as_ref(), &rewritten_sql);

                    table.register(
                        &ctx,
                        engine,
                        (&table.files, &table.selections),
                        &object_store_url,
                        req.time_range,
                    )?;
                    dataframe = ctx.sql(planned).await.map_err(plan_error(planned))?;
                }
            }

            ensure_within_scan_limit(scanned_rows, engine.max_scan_rows)?;

            let limit = counted
                .as_ref()
                .map_or(req.limit, |counted| counted.result_limit(req.limit));

            match &counted {
                // The index's counts join the rows read: the result is read whole first.
                Some(counted) => {
                    let (schema, mut batches) = collect_planned(dataframe, limit).await?;

                    counted.add_to(&mut batches, schema.clone())?;
                    Rows::Collected(schema, batches)
                }
                None => Rows::Pending(dataframe, limit),
            }
        }
    };

    Ok(Planned {
        rows,
        scanned_rows,
        started,
    })
}

/// The statement DataFusion runs over what `counted` leaves; `sql` itself without a count.
fn left_to_read<'a>(counted: Option<&'a Counted>, sql: &'a str) -> &'a str {
    counted.map_or(sql, |counted| counted.statement(sql))
}
