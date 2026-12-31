// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! A query answered a record batch at a time: [`QueryService::run_batches`].
//!
//! The query goes through what [`QueryService::run_tracked`] puts it through, only spread over the
//! life of the stream: the result cache first, then an admission slot and a place among the running
//! queries, both held until the last batch has been taken or the stream is dropped; a cancel asked
//! for meanwhile ends the stream. Masking is decided once from the column names and applied to each
//! batch as it is sent. A query whose result will be cached keeps its batches as they go by, up to
//! [`CACHED_ROWS`], and puts the result in the cache once the stream has ended.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use arrow::{array::RecordBatch, datatypes::SchemaRef};
use domain::{
    masking::ResultMasks,
    query::{QueryLanguage, QueryRequest, QueryResult, QueryResultCachePort},
};
use futures::{StreamExt, stream};
use kernel::{Error, Result, ids::Id, time::TimestampMicros};

use super::{ActiveQueryGuard, CANCEL_POLL_INTERVAL, QueryService, masked};
use crate::{
    app::search::SlotGuard,
    infra::query::{
        arrow_json::batches_to_json,
        batches::{BatchStream, QueryBatches},
        grants,
    },
};

#[cfg(test)]
mod tests;

/// The most rows a streamed result keeps for the result cache; a larger one is not cached.
pub const CACHED_ROWS: usize = 50_000;

/// What a caller that takes record batches gets.
pub enum QueryAnswer {
    /// The rows in hand: a cached result, a PromQL answer, a federated query.
    Rows(QueryResult),
    Batches(BatchAnswer),
}

/// A query on its way out, a batch at a time.
pub struct BatchAnswer {
    pub query: QueryBatches,
    /// How its columns are masked; `None` when nothing in it is.
    pub masks: Option<Arc<dyn ResultMasks>>,
    pub started: Instant,
}

impl QueryService {
    /// Like [`Self::run_tracked`], a SQL query of this cluster answered with its record batches as
    /// the engine produces them. Any other query, and every query where no engine can do that, is
    /// answered with its rows.
    pub async fn run_batches(
        &self,
        req: QueryRequest,
        user_id: Id,
        role_key: &str,
    ) -> Result<QueryAnswer> {
        let federated = req
            .federation_clusters
            .iter()
            .any(|cluster| !cluster.eq_ignore_ascii_case("local"));

        let engine = match &self.batches {
            Some(engine) if req.language == QueryLanguage::Sql && !federated => engine.clone(),
            _ => {
                let result = self.run_tracked(req, user_id, role_key).await?;
                return Ok(QueryAnswer::Rows(result));
            }
        };

        let started = Instant::now();
        let now = TimestampMicros::now().0;
        let role_filter = grants::current().cache_role(role_key);

        if let Some(cache) = &self.result_cache
            && let Some(hit) = cache.get(&req, &role_filter, now).await
        {
            let hit = masked(hit, self.masks(&req).await)?;
            return Ok(QueryAnswer::Rows(hit));
        }

        let slot = self.admission.admit_for_role(role_key).await?;
        let (cancel, _, guard) = self.track_query(&req, user_id, Id::new());

        let run = async { futures::join!(engine.execute_batches(req.clone()), self.masks(&req)) };

        let (query, masks) = tokio::select! {
            biased;
            answered = run => answered,
            () = cancelled(&cancel) => return Err(Error::cancelled("query cancelled")),
        };

        let query = query?;

        let columns = query
            .schema
            .fields()
            .iter()
            .map(|field| field.name().clone())
            .collect::<Vec<_>>();

        let masks = masks?.and_then(|masks| masks.for_columns(&columns));

        let fill = self
            .result_cache
            .clone()
            .filter(|cache| cache.caches(&req, now))
            .map(|cache| Fill {
                cache,
                req,
                role_filter,
                now,
                schema: query.schema.clone(),
                scanned_rows: query.scanned_rows,
                started,
                batches: Vec::new(),
                rows: 0,
            });

        let watched = Watched {
            batches: query.batches,
            cancel,
            fill,
            done: false,
            _slot: slot,
            _guard: guard,
        };

        Ok(QueryAnswer::Batches(BatchAnswer {
            query: QueryBatches {
                schema: query.schema,
                batches: watched.into_stream(),
                scanned_rows: query.scanned_rows,
            },
            masks,
            started,
        }))
    }
}

/// Resolves once the query is cancelled.
async fn cancelled(cancel: &AtomicBool) {
    while !cancel.load(Ordering::Relaxed) {
        tokio::time::sleep(CANCEL_POLL_INTERVAL).await;
    }
}

/// The batches of a running query, with what it holds while it runs.
struct Watched {
    batches: BatchStream,
    cancel: Arc<AtomicBool>,
    fill: Option<Fill>,
    done: bool,
    _slot: SlotGuard,
    _guard: ActiveQueryGuard,
}

impl Watched {
    fn into_stream(self) -> BatchStream {
        Box::pin(stream::unfold(self, |mut watched| async move {
            watched.next().await.map(|batch| (batch, watched))
        }))
    }

    async fn next(&mut self) -> Option<Result<RecordBatch>> {
        if self.done {
            return None;
        }

        let item = tokio::select! {
            biased;
            item = self.batches.next() => item,
            () = cancelled(&self.cancel) => Some(Err(Error::cancelled("query cancelled"))),
        };

        match item {
            Some(Ok(batch)) => {
                if let Some(fill) = &mut self.fill
                    && !fill.keep(&batch)
                {
                    self.fill = None;
                }

                Some(Ok(batch))
            }
            Some(Err(error)) => {
                self.done = true;
                self.fill = None;
                Some(Err(error))
            }
            None => {
                self.done = true;

                if let Some(fill) = self.fill.take() {
                    fill.put().await;
                }

                None
            }
        }
    }
}

/// A result kept for the cache while it is sent.
struct Fill {
    cache: Arc<dyn QueryResultCachePort>,
    req: QueryRequest,
    role_filter: String,
    now: i64,
    schema: SchemaRef,
    scanned_rows: u64,
    started: Instant,
    batches: Vec<RecordBatch>,
    rows: usize,
}

impl Fill {
    /// Keeps `batch`; `false` once the result has grown too large to cache.
    fn keep(&mut self, batch: &RecordBatch) -> bool {
        self.rows += batch.num_rows();
        self.batches.push(batch.clone());
        self.rows <= CACHED_ROWS
    }

    async fn put(self) {
        let (mut columns, rows) = batches_to_json(&self.batches);

        if columns.is_empty() {
            columns = self
                .schema
                .fields()
                .iter()
                .map(|field| field.name().clone())
                .collect();
        }

        let result = QueryResult {
            columns,
            rows,
            scanned_rows: self.scanned_rows,
            duration: self.started.elapsed().as_micros() as u64,
            federation: None,
        };

        self.cache
            .put(&self.req, &self.role_filter, self.now, result)
            .await;
    }
}
