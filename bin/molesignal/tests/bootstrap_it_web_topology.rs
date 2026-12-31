// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! `/api/v1/web/topology` 端点冒烟。
//!
//! happy: 注入若干 `service_graph_edges` → 查询窗口聚合返 nodes / edges
//! sad:   `to < from` → 400 invalid

mod common;

use kernel::{ids::Id, time::TimestampMicros};
use serde_json::Value;
use service_graph::EdgeSnapshot;

#[tokio::test]
async fn topology_empty_window_returns_empty_graph() {
    if common::skip_unless_enabled() {
        return;
    }
    let s = common::TestServer::start().await;
    let (hk, hv) = s.auth_header();

    // 2020-01-01T00:00:00Z .. 2020-01-01T00:01:00Z, in epoch microseconds.
    let from = 1_577_836_800_000_000_i64;
    let to = from + 60_000_000;
    let resp = s
        .client
        .get(format!(
            "{}/api/v1/web/topology?from={from}&to={to}",
            s.base_url
        ))
        .header(hk, &hv)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "got {}", resp.status());
    let body: Value = resp.json().await.unwrap();
    let nodes = body.get("nodes").and_then(Value::as_array).unwrap();
    let edges = body.get("edges").and_then(Value::as_array).unwrap();
    assert!(nodes.is_empty());
    assert!(edges.is_empty());
}

#[tokio::test]
async fn topology_invalid_window_rejected() {
    if common::skip_unless_enabled() {
        return;
    }
    let s = common::TestServer::start().await;
    let (hk, hv) = s.auth_header();

    let resp = s
        .client
        .get(format!(
            "{}/api/v1/web/topology?from=1717200000000000&to=1714521600000000",
            s.base_url
        ))
        .header(hk, &hv)
        .send()
        .await
        .unwrap();
    // to < from → handler 内 Error::invalid → 400
    assert_eq!(resp.status().as_u16(), 400);
}

#[tokio::test]
async fn topology_aggregates_seeded_edges() {
    if common::skip_unless_enabled() {
        return;
    }
    let s = common::TestServer::start().await;
    let (hk, hv) = s.auth_header();

    // 直接通过 service_graph_repo 注入一条 web→api 的边
    let bucket_at = chrono::Utc::now()
        .timestamp_micros()
        .saturating_sub(60_000_000);
    s.state
        .telemetry
        .service_graph
        .insert_many(&[EdgeSnapshot {
            id: Id::new(),
            org_id: s.root_org_id.clone(),
            client_service: "web".into(),
            server_service: "api".into(),
            environment: "prod".into(),
            bucket_at,
            request_count: 120,
            error_count: 6,
            p50_time: Some(2_000),
            p95_time: Some(7_000),
            p99_time: Some(11_000),
        }])
        .await
        .unwrap();

    let to = TimestampMicros::now().0;
    let from = to - 10 * 60 * 1_000_000;
    let resp = s
        .client
        .get(format!(
            "{}/api/v1/web/topology?from={from}&to={to}",
            s.base_url
        ))
        .header(hk, &hv)
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "got {}", resp.status());
    let body: Value = resp.json().await.unwrap();
    let edges = body.get("edges").and_then(Value::as_array).unwrap();
    assert!(
        edges
            .iter()
            .any(|e| e["source"] == "web" && e["target"] == "api"),
        "expected web→api edge in {body}"
    );
}
