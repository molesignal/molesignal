// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

use arrow::{
    array::{Array, ArrayRef, DictionaryArray, Int64Array, RecordBatch},
    datatypes::{DataType, Field, Int32Type, Schema},
};
use domain::{query::QueryLanguage, stream::StreamType};
use futures::StreamExt;
use kernel::{
    ids::Id,
    time::{TimeRange, TimestampMicros},
};
use parking_lot::Mutex;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::Server;

use super::*;
use crate::api::grpc::query_server::QueryExecutionGrpc;

/// 记录收到的请求，返回带标记的结果；`fail` 让所有调用以 400 失败。
#[derive(Default)]
struct Fake {
    seen: Mutex<Vec<String>>,
    fail: bool,
}

impl Fake {
    fn answer(&self, tag: &str, req: &QueryRequest) -> Result<QueryResult> {
        self.seen.lock().push(format!("{tag}:{}", req.statement));

        if self.fail {
            return Err(Error::invalid("query could not be planned"));
        }

        Ok(QueryResult {
            columns: vec![tag.to_owned()],
            rows: vec![vec![serde_json::json!(req.statement)]],
            scanned_rows: 7,
            duration: 1,
            federation: None,
        })
    }
}

#[async_trait]
impl QueryEngine for Fake {
    async fn execute(&self, req: QueryRequest) -> Result<QueryResult> {
        self.answer("sql", &req)
    }

    async fn execute_dataset(
        &self,
        req: QueryRequest,
        dataset_type: DatasetTypeId,
    ) -> Result<QueryResult> {
        self.answer(&format!("dataset={dataset_type}"), &req)
    }

    async fn explain(&self, req: QueryRequest) -> Result<String> {
        self.seen.lock().push(format!("explain:{}", req.statement));
        Ok("Projection: count(*)".into())
    }
}

#[async_trait]
impl PromqlEngine for Fake {
    async fn execute(&self, req: QueryRequest) -> Result<QueryResult> {
        self.answer("promql", &req)
    }

    async fn query_exemplars(&self, req: QueryRequest) -> Result<PrometheusExemplarQueryResult> {
        self.seen
            .lock()
            .push(format!("exemplars:{}", req.statement));

        Ok(PrometheusExemplarQueryResult {
            series: Vec::new(),
            truncated: true,
        })
    }
}

/// `rows` rows of a number and a dictionary-encoded service name.
fn batch(rows: i64) -> RecordBatch {
    let services: DictionaryArray<Int32Type> = (0..rows)
        .map(|row| Some(if row % 2 == 0 { "api" } else { "web" }))
        .collect();
    let schema = Schema::new(vec![
        Field::new("n", DataType::Int64, false),
        Field::new("service", services.data_type().clone(), true),
    ]);

    RecordBatch::try_new(
        Arc::new(schema),
        vec![
            Arc::new(Int64Array::from_iter_values(0..rows)) as ArrayRef,
            Arc::new(services),
        ],
    )
    .unwrap()
}

#[async_trait]
impl BatchQueryEngine for Fake {
    async fn execute_batches(&self, req: QueryRequest) -> Result<QueryBatches> {
        self.seen.lock().push(format!("batches:{}", req.statement));

        if self.fail {
            return Err(Error::invalid("query could not be planned"));
        }

        let batches = vec![batch(3), batch(2_000)];

        Ok(QueryBatches::collected(batches[0].schema(), batches, 7))
    }
}

async fn serve(engine: Arc<Fake>) -> String {
    serve_limited(engine, 8 * 1024 * 1024).await
}

/// A querier that sends messages of at most `max_message_bytes`.
async fn serve_limited(engine: Arc<Fake>, max_message_bytes: usize) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let service = QueryExecutionGrpc::new(engine.clone(), engine.clone())
        .with_batches(engine, max_message_bytes)
        .into_server();

    tokio::spawn(
        Server::builder()
            .add_service(service)
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );

    addr
}

struct Peers(Vec<PeerInfo>);

#[async_trait]
impl ClusterRegistry for Peers {
    async fn list_role(&self, role: PeerRole) -> Vec<PeerInfo> {
        if role == PeerRole::Querier {
            self.0.clone()
        } else {
            Vec::new()
        }
    }
}

fn peer(node_id: &str, addr: &str) -> PeerInfo {
    PeerInfo {
        node_id: node_id.into(),
        advertise_addr: addr.into(),
        roles: vec![PeerRole::Querier],
    }
}

fn client(peers: Vec<PeerInfo>) -> Arc<RemoteQueryClient> {
    RemoteQueryClient::new(Arc::new(Peers(peers)), 8 * 1024 * 1024)
}

fn request(statement: &str, language: QueryLanguage) -> QueryRequest {
    QueryRequest {
        org_id: Id::from_string("org-1"),
        language,
        statement: statement.into(),
        time_range: TimeRange::new(TimestampMicros(0), TimestampMicros(10_000_000)),
        stream: Some(domain::query::StreamHint {
            name: "app".into(),
            stream_type: StreamType::LOGS,
        }),
        limit: Some(5),
        step: None,
        federation_clusters: Vec::new(),
    }
}

#[tokio::test]
async fn sql_queries_run_on_the_querier_and_return_its_result() {
    let engine = Arc::new(Fake::default());
    let addr = serve(engine.clone()).await;
    let sql = RemoteSqlEngine::new(client(vec![peer("q1", &addr)]));

    let result = sql
        .execute(request("SELECT count(*) FROM app", QueryLanguage::Sql))
        .await
        .unwrap();

    assert_eq!(result.columns, vec!["sql"]);
    assert_eq!(result.rows[0][0], "SELECT count(*) FROM app");
    assert_eq!(result.scanned_rows, 7);
    assert_eq!(*engine.seen.lock(), vec!["sql:SELECT count(*) FROM app"]);
}

#[tokio::test]
async fn dataset_queries_name_the_physical_dataset() {
    let engine = Arc::new(Fake::default());
    let addr = serve(engine.clone()).await;
    let sql = RemoteSqlEngine::new(client(vec![peer("q1", &addr)]));
    let dataset = DatasetTypeId::new("builtin.logs.records").unwrap();

    sql.execute_dataset(request("SELECT 1 FROM app", QueryLanguage::Sql), dataset)
        .await
        .unwrap();

    assert_eq!(
        *engine.seen.lock(),
        vec!["dataset=builtin.logs.records:SELECT 1 FROM app"]
    );
}

#[tokio::test]
async fn explain_and_promql_operations_are_forwarded() {
    let engine = Arc::new(Fake::default());
    let addr = serve(engine.clone()).await;
    let shared = client(vec![peer("q1", &addr)]);
    let sql = RemoteSqlEngine::new(shared.clone());
    let promql = RemotePromqlEngine::new(shared);

    let plan = sql
        .explain(request("SELECT count(*) FROM app", QueryLanguage::Sql))
        .await
        .unwrap();
    let samples = promql
        .execute(request("up", QueryLanguage::Promql))
        .await
        .unwrap();
    let exemplars = promql
        .query_exemplars(request("up", QueryLanguage::Promql))
        .await
        .unwrap();

    assert_eq!(plan, "Projection: count(*)");
    assert_eq!(samples.columns, vec!["promql"]);
    assert!(exemplars.truncated);
    assert_eq!(
        *engine.seen.lock(),
        vec![
            "explain:SELECT count(*) FROM app",
            "promql:up",
            "exemplars:up"
        ]
    );
}

#[tokio::test]
async fn engine_errors_keep_their_kind() {
    let engine = Arc::new(Fake {
        fail: true,
        ..Fake::default()
    });
    let addr = serve(engine).await;
    let sql = RemoteSqlEngine::new(client(vec![peer("q1", &addr)]));

    let error = sql
        .execute(request("SELECT nope FROM app", QueryLanguage::Sql))
        .await
        .unwrap_err();

    assert_eq!(error.http_status_code(), 400);
    assert!(error.to_string().contains("could not be planned"));
}

#[tokio::test]
async fn an_unreachable_querier_is_skipped() {
    let engine = Arc::new(Fake::default());
    let live = serve(engine.clone()).await;
    let sql = RemoteSqlEngine::new(client(vec![peer("down", "127.0.0.1:1"), peer("up", &live)]));

    sql.execute(request("SELECT 1 FROM app", QueryLanguage::Sql))
        .await
        .unwrap();

    assert_eq!(engine.seen.lock().len(), 1);
}

/// Queries of one stream all run on the same querier, whichever order the registry lists them in.
#[tokio::test]
async fn queries_of_one_stream_stay_on_one_querier() {
    let first = Arc::new(Fake::default());
    let second = Arc::new(Fake::default());
    let first_addr = serve(first.clone()).await;
    let second_addr = serve(second.clone()).await;

    for peers in [
        vec![peer("a", &first_addr), peer("b", &second_addr)],
        vec![peer("b", &second_addr), peer("a", &first_addr)],
    ] {
        let sql = RemoteSqlEngine::new(client(peers));

        for _ in 0..3 {
            sql.execute(request("SELECT 1 FROM app", QueryLanguage::Sql))
                .await
                .unwrap();
        }
    }

    let served = [first.seen.lock().len(), second.seen.lock().len()];
    assert!(served == [6, 0] || served == [0, 6], "{served:?}");
}

#[tokio::test]
async fn without_a_querier_the_query_is_unavailable() {
    let sql = RemoteSqlEngine::new(client(Vec::new()));
    let error = sql
        .execute(request("SELECT 1 FROM app", QueryLanguage::Sql))
        .await
        .unwrap_err();
    assert_eq!(error.http_status_code(), 503);
}

async fn batches_from(addr: &str) -> (QueryBatches, Vec<RecordBatch>) {
    let sql = RemoteSqlEngine::new(client(vec![peer("q1", addr)]));
    let mut query = sql
        .execute_batches(request("SELECT n, service FROM app", QueryLanguage::Sql))
        .await
        .unwrap();
    let batches = std::mem::replace(&mut query.batches, Box::pin(futures::stream::empty()))
        .map(|batch| batch.unwrap())
        .collect()
        .await;

    (query, batches)
}

#[tokio::test]
async fn batches_reach_the_asking_node_as_the_querier_produced_them() {
    let engine = Arc::new(Fake::default());
    let addr = serve(engine.clone()).await;
    let (query, batches) = batches_from(&addr).await;

    assert_eq!(query.scanned_rows, 7);
    assert_eq!(query.schema, batch(1).schema());
    assert_eq!(batches, vec![batch(3), batch(2_000)]);
    assert_eq!(
        *engine.seen.lock(),
        vec!["batches:SELECT n, service FROM app"]
    );
}

#[tokio::test]
async fn a_batch_too_large_for_one_message_arrives_in_parts() {
    let engine = Arc::new(Fake::default());
    // Room for about 4 KiB of Arrow data per message: the 2000-row batch does not fit.
    let addr = serve_limited(engine, 64 * 1024 + 4 * 1024).await;
    let (_, batches) = batches_from(&addr).await;

    assert!(batches.len() > 2, "{} batches", batches.len());

    let rows = arrow::compute::concat_batches(&batch(1).schema(), &batches[1..]).unwrap();

    assert_eq!(rows, batch(2_000));
}

#[tokio::test]
async fn a_query_the_querier_cannot_plan_fails_before_any_batch() {
    let engine = Arc::new(Fake {
        fail: true,
        ..Fake::default()
    });
    let addr = serve(engine).await;
    let sql = RemoteSqlEngine::new(client(vec![peer("q1", &addr)]));

    let error = sql
        .execute_batches(request("SELECT nope FROM app", QueryLanguage::Sql))
        .await
        .err()
        .expect("planning fails");

    assert!(matches!(error, Error::InvalidArgument(_)));
}
