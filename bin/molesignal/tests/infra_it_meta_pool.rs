// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! The metadata pool on a real Postgres.

mod common;

use std::time::Duration;

use common::{skip_unless_enabled, test_database};
use postgres::MetaStore;
use settings::MetaDatabaseSettings;
use sqlx::PgPool;

async fn backend(pool: &PgPool) -> i32 {
    sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(pool)
        .await
        .expect("ask which backend answers")
}

/// Postgres drops its connections when it restarts or fails over. One that was idle meanwhile is
/// replaced before a statement goes to it.
#[tokio::test]
async fn a_connection_that_died_while_idle_is_replaced() {
    if skip_unless_enabled() {
        return;
    }

    let (dsn, _pg) = test_database().await;

    let store = MetaStore::connect_no_migrate(&MetaDatabaseSettings {
        dsn: dsn.clone(),
        min_connections: 1,
        max_connections: 1,
    })
    .await
    .expect("connect the pool");

    let first = backend(&store.pool).await;
    assert_eq!(backend(&store.pool).await, first, "one connection, reused");

    let other = PgPool::connect(&dsn).await.expect("connect beside it");

    let ended: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1)")
        .bind(first)
        .fetch_one(&other)
        .await
        .expect("end the pool's connection");

    assert!(ended);

    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_ne!(backend(&store.pool).await, first);
}
