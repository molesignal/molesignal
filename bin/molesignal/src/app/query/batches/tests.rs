// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

use std::time::Duration;

use arrow::{
    array::{ArrayRef, Int64Array},
    datatypes::{DataType, Field, Schema},
};
use async_trait::async_trait;
use domain::query::{PromqlEngine, QueryEngine};
use futures::StreamExt;
use kernel::time::TimeRange;
use parking_lot::Mutex;

use super::*;
use crate::{
    app::search::{AdmissionConfig, AdmissionController},
    infra::query::batches::BatchQueryEngine,
};

fn result(tag: &str) -> QueryResult {
    QueryResult {
        columns: vec![tag.to_owned()],
        rows: vec![vec![serde_json::json!(1)]],
        scanned_rows: 1,
        duration: 0,
        federation: None,
    }
}

fn batch(rows: i64) -> RecordBatch {
    RecordBatch::try_new(
        Arc::new(Schema::new(vec![Field::new("n", DataType::Int64, false)])),
        vec![Arc::new(Int64Array::from_iter_values(0..rows)) as ArrayRef],
    )
    .unwrap()
}

struct Rows;

#[async_trait]
impl QueryEngine for Rows {
    async fn execute(&self, _req: QueryRequest) -> Result<QueryResult> {
        Ok(result("rows"))
    }
}

#[async_trait]
impl PromqlEngine for Rows {
    async fn execute(&self, _req: QueryRequest) -> Result<QueryResult> {
        Ok(result("promql"))
    }
}

/// Answers with `batches`, then with nothing more for ever when `hang` is set.
struct Batches {
    batches: Vec<RecordBatch>,
    hang: bool,
    calls: Mutex<usize>,
}

impl Batches {
    fn new(batches: Vec<RecordBatch>, hang: bool) -> Arc<Self> {
        Arc::new(Self {
            batches,
            hang,
            calls: Mutex::new(0),
        })
    }
}

#[async_trait]
impl BatchQueryEngine for Batches {
    async fn execute_batches(&self, _req: QueryRequest) -> Result<QueryBatches> {
        *self.calls.lock() += 1;

        let schema = batch(1).schema();
        let ready = futures::stream::iter(self.batches.clone().into_iter().map(Ok));
        let batches: BatchStream = match self.hang {
            true => Box::pin(ready.chain(futures::stream::pending())),
            false => Box::pin(ready),
        };

        Ok(QueryBatches {
            schema,
            batches,
            scanned_rows: 9,
        })
    }
}

/// A result cache that caches every query and keeps what it is given.
#[derive(Default)]
struct Cache {
    hit: Option<QueryResult>,
    puts: Mutex<Vec<QueryResult>>,
}

#[async_trait]
impl QueryResultCachePort for Cache {
    fn caches(&self, _req: &QueryRequest, _now_micros: i64) -> bool {
        true
    }

    async fn get(&self, _req: &QueryRequest, _role: &str, _now: i64) -> Option<QueryResult> {
        self.hit.clone()
    }

    async fn put(&self, _req: &QueryRequest, _role: &str, _now: i64, result: QueryResult) {
        self.puts.lock().push(result);
    }
}

fn service(engine: Arc<Batches>, cache: Arc<Cache>) -> QueryService {
    QueryService::new(
        Arc::new(Rows),
        Arc::new(Rows),
        Arc::new(AdmissionController::new(AdmissionConfig::default())),
    )
    .with_batch_engine(engine)
    .with_result_cache(cache)
}

fn sql() -> QueryRequest {
    QueryRequest {
        org_id: Id::from_string("org"),
        language: QueryLanguage::Sql,
        statement: "SELECT n FROM app".into(),
        time_range: TimeRange::new(TimestampMicros(0), TimestampMicros(1)),
        stream: None,
        limit: None,
        step: None,
        federation_clusters: vec![],
    }
}

async fn answer(service: &QueryService, req: QueryRequest) -> QueryAnswer {
    service
        .run_batches(req, Id::from_string("user"), "admin")
        .await
        .unwrap()
}

fn batches_of(answer: QueryAnswer) -> BatchAnswer {
    match answer {
        QueryAnswer::Batches(answer) => answer,
        QueryAnswer::Rows(result) => panic!("rows {:?}", result.columns),
    }
}

#[tokio::test]
async fn promql_and_federated_queries_answer_with_their_rows() {
    let engine = Batches::new(vec![batch(2)], false);
    let service = service(engine.clone(), Arc::default());

    let promql = QueryRequest {
        language: QueryLanguage::Promql,
        ..sql()
    };
    let federated = QueryRequest {
        federation_clusters: vec!["local".into(), "eu".into()],
        ..sql()
    };

    assert!(
        matches!(answer(&service, promql).await, QueryAnswer::Rows(rows) if rows.columns == ["promql"])
    );
    assert!(
        matches!(answer(&service, federated).await, QueryAnswer::Rows(rows) if rows.columns == ["rows"])
    );
    assert_eq!(*engine.calls.lock(), 0);
}

#[tokio::test]
async fn a_cached_result_answers_without_running_the_query() {
    let engine = Batches::new(vec![batch(2)], false);
    let cache = Arc::new(Cache {
        hit: Some(result("cached")),
        ..Cache::default()
    });

    let answer = answer(&service(engine.clone(), cache), sql()).await;

    assert!(matches!(answer, QueryAnswer::Rows(rows) if rows.columns == ["cached"]));
    assert_eq!(*engine.calls.lock(), 0);
}

#[tokio::test]
async fn sql_answers_with_batches_and_is_cached_once_they_are_all_taken() {
    let cache = Arc::new(Cache::default());
    let service = service(Batches::new(vec![batch(2), batch(3)], false), cache.clone());
    let mut answer = batches_of(answer(&service, sql()).await);

    assert_eq!(answer.query.scanned_rows, 9);
    assert_eq!(service.registry().list_for(None).len(), 1);

    let first = answer.query.batches.next().await.unwrap().unwrap();

    assert_eq!(first.num_rows(), 2);
    assert!(cache.puts.lock().is_empty(), "cached before the end");

    let rest = answer.query.batches.collect::<Vec<_>>().await;

    assert_eq!(rest.len(), 1);
    assert!(service.registry().list_for(None).is_empty());

    let puts = cache.puts.lock();

    assert_eq!(puts.len(), 1);
    assert_eq!(puts[0].columns, ["n"]);
    assert_eq!(puts[0].rows.len(), 5);
    assert_eq!(puts[0].scanned_rows, 9);
}

#[tokio::test]
async fn a_result_too_large_to_keep_is_not_cached() {
    let cache = Arc::new(Cache::default());
    let large = batch(CACHED_ROWS as i64 + 1);
    let service = service(Batches::new(vec![large], false), cache.clone());

    let rows = batches_of(answer(&service, sql()).await)
        .query
        .batches
        .map(|batch| batch.unwrap().num_rows())
        .collect::<Vec<_>>()
        .await;

    assert_eq!(rows, [CACHED_ROWS + 1]);
    assert!(cache.puts.lock().is_empty());
}

#[tokio::test]
async fn a_cancel_ends_the_stream_and_frees_the_query() {
    let cache = Arc::new(Cache::default());
    let service = service(Batches::new(vec![batch(2)], true), cache.clone());
    let mut answer = batches_of(answer(&service, sql()).await);

    answer.query.batches.next().await.unwrap().unwrap();

    let running = service.registry().list_for(None);

    service.registry().cancel(&running[0].id).unwrap();

    let next = tokio::time::timeout(Duration::from_secs(5), answer.query.batches.next())
        .await
        .expect("the cancel ends the wait");

    assert!(matches!(next, Some(Err(Error::Cancelled(_)))));
    assert!(answer.query.batches.next().await.is_none());

    drop(answer);

    assert!(service.registry().list_for(None).is_empty());
    assert!(cache.puts.lock().is_empty());
}
