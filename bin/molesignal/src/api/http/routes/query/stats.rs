// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! `POST /api/v1/query?stats=true`: the JSON answer carries what the query read under `stats`
//! (see [`crate::infra::query::stats`]). A result served from the result cache read nothing and
//! says so.

use std::{future::Future, sync::Arc};

use domain::query::QueryResult;
use serde_json::Value;

use crate::infra::query::stats::{self, QueryStats};

/// Counters for the query when its caller asked for them.
pub(super) fn requested(asked: bool) -> Option<Arc<QueryStats>> {
    asked.then(QueryStats::new)
}

/// Runs `future`, counting into `stats` when there are any.
pub(super) async fn counted<F: Future>(stats: Option<Arc<QueryStats>>, future: F) -> F::Output {
    match stats {
        Some(stats) => stats::scope(stats, future).await,
        None => future.await,
    }
}

/// The JSON body of `out`, with `stats` when the query counted.
pub(super) fn body(out: &QueryResult, stats: Option<&QueryStats>) -> Vec<u8> {
    let Some(stats) = stats else {
        return serde_json::to_vec(out).unwrap_or_default();
    };

    let mut body = serde_json::to_value(out).unwrap_or(Value::Null);

    if let Value::Object(fields) = &mut body {
        fields.insert(
            "stats".into(),
            serde_json::to_value(stats.snapshot()).unwrap_or(Value::Null),
        );
    }

    serde_json::to_vec(&body).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result() -> QueryResult {
        QueryResult {
            columns: vec!["n".into()],
            rows: vec![vec![Value::from(1)]],
            scanned_rows: 10,
            duration: 2,
            federation: None,
        }
    }

    #[test]
    fn the_answer_carries_stats_only_when_asked() {
        let plain: Value = serde_json::from_slice(&body(&result(), None)).unwrap();
        assert!(plain.get("stats").is_none());

        let stats = requested(true).expect("asked");
        stats.object_read(64);

        let counted: Value = serde_json::from_slice(&body(&result(), Some(&stats))).unwrap();

        assert_eq!(counted["stats"]["objectReads"], 1);
        assert_eq!(counted["stats"]["objectReadBytes"], 64);
        assert_eq!(counted["rows"], plain["rows"]);
        assert!(requested(false).is_none());
    }
}
