// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! `query.v1.QueryExecutionService` 的 server 端：用本节点的引擎执行其它节点转来的查询。
//!
//! 执行的是本地引擎（多个 querier 时由它们协调分片），不经过 `QueryService` 的准入控制、
//! 结果缓存与脱敏：这些在接收用户请求的节点上已经执行过。`ExecuteBatches` 把 SQL 查询的
//! record batch 算出一批发一批（见 [`crate::infra::query::remote`]）。

use std::{pin::Pin, sync::Arc};

use domain::{
    query::{PromqlEngine, QueryEngine, QueryRequest},
    storage::DatasetTypeId,
};
use futures::{Stream, StreamExt};
use kernel::Result;
use protocol::query::v1::{
    ExecuteBatchesRequest, ExecuteBatchesResponse, ExecuteOp, ExecuteRequest, ExecuteResponse,
    query_execution_service_server::{QueryExecutionService, QueryExecutionServiceServer},
};
use serde::Serialize;
use tonic::{Request, Response, Status};

use crate::infra::{
    cluster::grpc_status::error_to_status,
    query::{
        batches::BatchQueryEngine,
        grants::{self, ReadGrants},
        remote::batch_responses,
    },
};

type BatchResponses =
    Pin<Box<dyn Stream<Item = std::result::Result<ExecuteBatchesResponse, Status>> + Send>>;

pub struct QueryExecutionGrpc {
    sql: Arc<dyn QueryEngine>,
    promql: Arc<dyn PromqlEngine>,
    /// The engine `ExecuteBatches` runs on, and the largest message it may send.
    batches: Option<(Arc<dyn BatchQueryEngine>, usize)>,
}

impl QueryExecutionGrpc {
    pub fn new(sql: Arc<dyn QueryEngine>, promql: Arc<dyn PromqlEngine>) -> Self {
        Self {
            sql,
            promql,
            batches: None,
        }
    }

    pub fn with_batches(
        mut self,
        engine: Arc<dyn BatchQueryEngine>,
        max_message_bytes: usize,
    ) -> Self {
        self.batches = Some((engine, max_message_bytes));
        self
    }

    pub fn into_server(self) -> QueryExecutionServiceServer<Self> {
        QueryExecutionServiceServer::new(self)
    }

    async fn run(
        &self,
        op: i32,
        req: QueryRequest,
        dataset_type: String,
    ) -> std::result::Result<Vec<u8>, Status> {
        match ExecuteOp::try_from(op).unwrap_or(ExecuteOp::Unspecified) {
            ExecuteOp::Sql => encode(self.sql.execute(req).await),
            ExecuteOp::SqlDataset => {
                let dataset = DatasetTypeId::new(dataset_type)
                    .map_err(|error| Status::invalid_argument(error.to_string()))?;
                encode(self.sql.execute_dataset(req, dataset).await)
            }
            ExecuteOp::SqlExplain => encode(self.sql.explain(req).await),
            ExecuteOp::Promql => encode(self.promql.execute(req).await),
            ExecuteOp::PromqlExemplars => encode(self.promql.query_exemplars(req).await),
            ExecuteOp::Unspecified => Err(Status::invalid_argument("execute op unspecified")),
        }
    }
}

fn encode<T: Serialize>(result: Result<T>) -> std::result::Result<Vec<u8>, Status> {
    let value = result.map_err(error_to_status)?;
    serde_json::to_vec(&value).map_err(|error| Status::internal(format!("encode result: {error}")))
}

fn read_grants<T>(request: &Request<T>) -> ReadGrants {
    ReadGrants::from_header(
        request
            .metadata()
            .get(grants::HEADER)
            .and_then(|value| value.to_str().ok()),
    )
}

#[tonic::async_trait]
impl QueryExecutionService for QueryExecutionGrpc {
    type ExecuteBatchesStream = BatchResponses;

    async fn execute_batches(
        &self,
        request: Request<ExecuteBatchesRequest>,
    ) -> std::result::Result<Response<Self::ExecuteBatchesStream>, Status> {
        let (engine, max_message_bytes) = self
            .batches
            .clone()
            .ok_or_else(|| Status::unimplemented("this node answers no query with batches"))?;

        // The query runs with the read grants of the caller it came from.
        let grants = read_grants(&request);
        let req: QueryRequest = serde_json::from_slice(&request.into_inner().request)
            .map_err(|error| Status::invalid_argument(format!("query decode: {error}")))?;

        let query = grants::scope(grants, engine.execute_batches(req))
            .await
            .map_err(error_to_status)?;
        let responses = batch_responses(query, max_message_bytes).map_err(error_to_status)?;

        Ok(Response::new(
            responses
                .map(|response| response.map_err(error_to_status))
                .boxed(),
        ))
    }

    async fn execute(
        &self,
        request: Request<ExecuteRequest>,
    ) -> std::result::Result<Response<ExecuteResponse>, Status> {
        // The query runs with the read grants of the caller it came from.
        let grants = read_grants(&request);

        let ExecuteRequest {
            op,
            request,
            dataset_type,
        } = request.into_inner();

        let req: QueryRequest = serde_json::from_slice(&request)
            .map_err(|error| Status::invalid_argument(format!("query decode: {error}")))?;

        let result = grants::scope(grants, self.run(op, req, dataset_type)).await?;

        Ok(Response::new(ExecuteResponse {
            result: result.into(),
        }))
    }
}
