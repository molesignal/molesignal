// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! A SQL query's rows as the engine produces them, a record batch at a time, for a caller that
//! passes them on as they come instead of holding the whole result: the web console's Arrow IPC
//! answer of `/api/v1/query`.
//!
//! The rows stay in Arrow form the whole way. [`domain::query::QueryEngine`] still answers with
//! JSON rows for everyone else; an engine that can also do this implements [`BatchQueryEngine`].

use std::pin::Pin;

use arrow::{array::RecordBatch, datatypes::SchemaRef};
use async_trait::async_trait;
use domain::query::QueryRequest;
use futures::{Stream, stream};
use kernel::Result;

/// Record batches in the order the query yields them. Dropping the stream stops the query.
pub type BatchStream = Pin<Box<dyn Stream<Item = Result<RecordBatch>> + Send>>;

/// A query on its way out of the engine.
pub struct QueryBatches {
    /// The columns of every batch.
    pub schema: SchemaRef,
    pub batches: BatchStream,
    /// The rows the query reads, known before it runs: the files it reads are chosen first.
    pub scanned_rows: u64,
}

impl QueryBatches {
    /// Batches already in hand: a query that has to read everything before it can answer (a page
    /// read in time order, a count answered from the index) still answers as batches.
    pub fn collected(schema: SchemaRef, batches: Vec<RecordBatch>, scanned_rows: u64) -> Self {
        Self {
            schema,
            batches: Box::pin(stream::iter(batches.into_iter().map(Ok))),
            scanned_rows,
        }
    }
}

/// A SQL engine that can answer with record batches as they are produced.
#[async_trait]
pub trait BatchQueryEngine: Send + Sync {
    /// Plans the query and starts it. Errors in planning come back here; errors while it runs come
    /// through the stream.
    async fn execute_batches(&self, req: QueryRequest) -> Result<QueryBatches>;
}
