// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Service graph aggregator + repository.
//!
//! Workflow:
//! 1. Before intake flushes a RecordBatch of the traces stream, it iterates over each span and
//!    accumulates the samples of each client->server edge, via
//!    [`ServiceGraphAggregator::record`], into `DashMap<EdgeKey, Bucket>`.
//! 2. At each minute boundary (when `bucket_at = floor(now / 60s)` changes),
//!    [`ServiceGraphAggregator::flush_due`] drains the buckets of the previous window, converts
//!    them to [`EdgeSnapshot`], and writes them to the `service_graph_edges` table through
//!    [`ServiceGraphRepository::insert_many`].
//! 3. HTTP `GET /api/v1/traces/service_graph` returns the edge set via
//!    [`ServiceGraphRepository::query`].
//!
//! Quantiles use a sliding sample per bucket (capped at 1024, so long tails cannot blow up
//! memory) plus a simplified nearest-rank.

use std::sync::Arc;

use ::domain::intake::{ServiceGraphObserver, SpanFields};
use dashmap::DashMap;
use kernel::{ids::Id, time::TimestampMicros};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use signals::trace_normalization::effective_service_name as canonical_effective_service_name;

mod pairing;
mod repository;

use pairing::{PairedSpan, Pairing};
pub use repository::{PgServiceGraphRepository, ServiceGraphRepository};

const BUCKET_SIZE_US: i64 = 60 * 1_000_000;
const SAMPLE_CAP: usize = 1024;

/// Spans remembered for children that arrive later, and as many children waiting for a parent.
const SPAN_CAP: usize = 100_000;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EdgeKey {
    pub org_id: Id,
    pub client_service: String,
    pub server_service: String,
    /// The caller's `deployment.environment(.name)`, else the callee's; empty when neither says.
    pub environment: String,
    pub bucket_at_micros: i64,
}

#[derive(Debug, Default)]
struct Bucket {
    request_count: u64,
    error_count: u64,
    samples_us: Vec<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EdgeSnapshot {
    pub id: Id,
    pub org_id: Id,
    pub client_service: String,
    pub server_service: String,
    #[serde(default)]
    pub environment: String,
    pub bucket_at: i64,
    pub request_count: u64,
    pub error_count: u64,
    /// Latency percentiles in microseconds; the columns keep the `_us` names.
    pub p50_time: Option<i64>,
    pub p95_time: Option<i64>,
    pub p99_time: Option<i64>,
}

pub struct ServiceGraphAggregator {
    buckets: DashMap<EdgeKey, Mutex<Bucket>>,
    pairing: Mutex<Pairing>,
}

impl Default for ServiceGraphAggregator {
    fn default() -> Self {
        Self {
            buckets: DashMap::new(),
            pairing: Mutex::new(Pairing::new(SPAN_CAP)),
        }
    }
}

impl ServiceGraphAggregator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records one edge sample derived from a span.
    /// `ts` is when the span occurred; `duration_us` is the end-to-end duration; `is_error` is
    /// derived from the status code.
    pub fn record(
        &self,
        org_id: &Id,
        client_service: &str,
        server_service: &str,
        ts: TimestampMicros,
        duration_us: i64,
        is_error: bool,
    ) {
        self.record_in(
            org_id,
            client_service,
            server_service,
            "",
            ts,
            duration_us,
            is_error,
        );
    }

    /// [`Self::record`] for an edge in `environment`.
    #[allow(clippy::too_many_arguments)]
    pub fn record_in(
        &self,
        org_id: &Id,
        client_service: &str,
        server_service: &str,
        environment: &str,
        ts: TimestampMicros,
        duration_us: i64,
        is_error: bool,
    ) {
        let bucket_at = (ts.0 / BUCKET_SIZE_US) * BUCKET_SIZE_US;

        let key = EdgeKey {
            org_id: org_id.clone(),
            client_service: client_service.to_string(),
            server_service: server_service.to_string(),
            environment: environment.to_string(),
            bucket_at_micros: bucket_at,
        };

        let entry = self.buckets.entry(key).or_default();
        let mut b = entry.lock();
        b.request_count += 1;

        if is_error {
            b.error_count += 1;
        }

        if b.samples_us.len() < SAMPLE_CAP {
            b.samples_us.push(duration_us.max(0));
        }
    }

    /// Observes one span: pairs it by span_id and parent-child relationship, and when the pair
    /// crosses services, accumulates one call edge.
    ///
    /// Pairing is bidirectional: when a child span arrives and its parent is already recorded
    /// (and the services differ) -> connect the edge immediately; if the parent has not arrived
    /// yet -> buffer the child and wait, backfilling when the parent arrives. Edge direction =
    /// parent (caller) service -> child (callee) service; the edge's latency and errors come from
    /// the **child span** (RED metrics from the callee's perspective). Parent and child spans in
    /// the same service form no edge.
    ///
    /// Note: the pairing state is held in the memory of a single process. In a distributed
    /// deployment, if the parent and child spans of the same trace land on different intake
    /// processes, they cannot be paired (fewer edges result, but never incorrect ones).
    #[allow(clippy::too_many_arguments)]
    pub fn observe_span(
        &self,
        org_id: &Id,
        trace_id: &str,
        span_id: &str,
        parent_span_id: Option<&str>,
        service: &str,
        ts: TimestampMicros,
        duration_us: i64,
        is_error: bool,
    ) {
        self.observe_span_in(
            org_id,
            trace_id,
            span_id,
            parent_span_id,
            service,
            "",
            ts,
            duration_us,
            is_error,
        );
    }

    /// [`Self::observe_span`] for a span of a service in `environment`: the
    /// edge is in the caller's environment, else in the callee's.
    #[allow(clippy::too_many_arguments)]
    pub fn observe_span_in(
        &self,
        org_id: &Id,
        trace_id: &str,
        span_id: &str,
        parent_span_id: Option<&str>,
        service: &str,
        environment: &str,
        ts: TimestampMicros,
        duration_us: i64,
        is_error: bool,
    ) {
        if trace_id.is_empty() || span_id.is_empty() {
            return;
        }

        let span = PairedSpan {
            service: service.to_string(),
            environment: environment.to_string(),
            ts,
            duration_us: duration_us.max(0),
            is_error,
            seen_at_us: TimestampMicros::now().0,
        };

        let pairs = self
            .pairing
            .lock()
            .observe(org_id, trace_id, span_id, parent_span_id, span);

        for (parent, child) in pairs {
            if parent.service != child.service {
                self.record_in(
                    org_id,
                    &parent.service,
                    &child.service,
                    edge_environment(&parent.environment, &child.environment),
                    child.ts,
                    child.duration_us,
                    child.is_error,
                );
            }
        }
    }

    /// Removes unpaired spans older than `cutoff_micros` (by observation wall-clock time) to
    /// prevent memory buildup. Called once per tick by the flush worker.
    pub fn prune(&self, cutoff_micros: i64) {
        self.pairing.lock().prune(cutoff_micros);
    }

    /// Drains all buckets with `bucket_at < cutoff` and converts them to snapshots.
    pub fn flush_due(&self, cutoff_micros: i64) -> Vec<EdgeSnapshot> {
        let mut drained: Vec<EdgeKey> = Vec::new();

        for kv in self.buckets.iter() {
            if kv.key().bucket_at_micros < cutoff_micros {
                drained.push(kv.key().clone());
            }
        }

        let mut snaps = Vec::with_capacity(drained.len());

        for key in drained {
            if let Some((k, m)) = self.buckets.remove(&key) {
                let b = m.into_inner();
                let mut s = b.samples_us;
                s.sort_unstable();

                let p = |q: f64| -> Option<i64> {
                    if s.is_empty() {
                        None
                    } else {
                        let idx = ((s.len() as f64) * q).ceil() as usize;
                        let idx = idx.saturating_sub(1).min(s.len() - 1);
                        Some(s[idx])
                    }
                };

                snaps.push(EdgeSnapshot {
                    id: Id::new(),
                    org_id: k.org_id,
                    client_service: k.client_service,
                    server_service: k.server_service,
                    environment: k.environment,
                    bucket_at: k.bucket_at_micros,
                    request_count: b.request_count,
                    error_count: b.error_count,
                    p50_time: p(0.50),
                    p95_time: p(0.95),
                    p99_time: p(0.99),
                });
            }
        }

        snaps
    }
}

/// The environment of an edge: the caller's, else the callee's.
fn edge_environment<'a>(caller: &'a str, callee: &'a str) -> &'a str {
    if caller.is_empty() { callee } else { caller }
}

/// A [`ServiceGraphObserver`] adapter that feeds trace event batches to
/// [`ServiceGraphAggregator`] on a side path.
///
/// Extracts fields following the OTLP/native trace intake convention: `trace_id` / `span_id` /
/// `parent_span_id` / `service.name` / `duration_ns` / `status_code` (events without a
/// Trace/Span ID are skipped).
pub struct ServiceGraphObserverImpl {
    agg: Arc<ServiceGraphAggregator>,
}

impl ServiceGraphObserverImpl {
    pub fn new(agg: Arc<ServiceGraphAggregator>) -> Self {
        Self { agg }
    }
}

impl ServiceGraphObserver for ServiceGraphObserverImpl {
    fn observe_spans(&self, org_id: &Id, spans: &[&dyn SpanFields]) {
        for span in spans {
            let Some(trace_id) = span.text("trace_id") else {
                continue;
            };

            let Some(span_id) = span.text("span_id") else {
                continue;
            };

            let service = effective_service_name(
                span.text("service.name"),
                span.text("service.namespace"),
                span.text("molesignal.execution.role"),
            );

            let parent = span.text("parent_span_id");
            let environment = ENVIRONMENT_FIELDS
                .iter()
                .find_map(|field| span.text(field))
                .unwrap_or_default();

            let duration_us = span.integer("duration_ns").unwrap_or(0) / 1_000;

            let is_error = span
                .text("status_code")
                .is_some_and(|status| status.eq_ignore_ascii_case("ERROR"));

            self.agg.observe_span_in(
                org_id,
                trace_id,
                span_id,
                parent,
                &service,
                environment,
                span.timestamp(),
                duration_us,
                is_error,
            );
        }
    }
}

/// The fields that say a span's environment, as APM reads them.
pub const ENVIRONMENT_FIELDS: [&str; 2] = ["deployment.environment.name", "deployment.environment"];

/// Returns the canonical service identity used by both live and recomputed graph edges.
pub fn effective_service_name(
    service: Option<&str>,
    namespace: Option<&str>,
    execution_role: Option<&str>,
) -> String {
    canonical_effective_service_name(service, namespace, execution_role)
}

#[cfg(test)]
mod tests {
    use ::domain::intake::RawEvent;

    use super::*;

    #[test]
    fn aggregator_buckets_by_minute_and_emits_quantiles() {
        let a = ServiceGraphAggregator::new();
        let org = Id("orgA".to_string());
        let base = TimestampMicros(120 * BUCKET_SIZE_US);
        for i in 0..100u32 {
            a.record(&org, "web", "api", base, i as i64 * 1_000, i % 10 == 0);
        }
        // next minute
        let next = TimestampMicros(121 * BUCKET_SIZE_US);
        a.record(&org, "web", "api", next, 5_000, false);

        let snaps = a.flush_due(121 * BUCKET_SIZE_US);
        assert_eq!(snaps.len(), 1);
        let s = &snaps[0];
        assert_eq!(s.request_count, 100);
        assert_eq!(s.error_count, 10);
        assert!(s.p50_time.unwrap() < s.p95_time.unwrap());
        assert!(s.p95_time.unwrap() <= s.p99_time.unwrap());
    }

    #[test]
    fn samples_capped() {
        let a = ServiceGraphAggregator::new();
        let org = Id("orgA".to_string());
        let base = TimestampMicros(0);
        for i in 0..(SAMPLE_CAP * 3) {
            a.record(&org, "a", "b", base, i as i64, false);
        }
        let snaps = a.flush_due(BUCKET_SIZE_US);
        assert_eq!(snaps[0].request_count, (SAMPLE_CAP * 3) as u64);
        // p99 must be < SAMPLE_CAP (which shows only the first cap samples were used)
        assert!(snaps[0].p99_time.unwrap() < SAMPLE_CAP as i64);
    }

    #[test]
    fn observe_pairs_parent_then_child_as_edge() {
        let a = ServiceGraphAggregator::new();
        let org = Id("o".to_string());
        let ts = TimestampMicros(120 * BUCKET_SIZE_US);
        // Parent (caller) span arrives first
        a.observe_span(&org, "trace-a", "p1", None, "web", ts, 10_000, false);
        // Child (callee) span arrives later, parent = p1
        a.observe_span(&org, "trace-a", "c1", Some("p1"), "api", ts, 5_000, true);
        let snaps = a.flush_due(121 * BUCKET_SIZE_US);
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].client_service, "web");
        assert_eq!(snaps[0].server_service, "api");
        assert_eq!(snaps[0].request_count, 1);
        assert_eq!(
            snaps[0].error_count, 1,
            "the error count follows the child span's status"
        );
    }

    #[test]
    fn observe_pairs_child_before_parent_via_backfill() {
        let a = ServiceGraphAggregator::new();
        let org = Id("o".to_string());
        let ts = TimestampMicros(120 * BUCKET_SIZE_US);
        // Child arrives first -> goes into waiting, no edge yet
        a.observe_span(&org, "trace-a", "c1", Some("p1"), "api", ts, 5_000, false);
        assert!(
            a.flush_due(121 * BUCKET_SIZE_US).is_empty(),
            "no edge before the parent arrives"
        );
        // Parent arrives -> backfilled into an edge
        a.observe_span(&org, "trace-a", "p1", None, "web", ts, 10_000, false);
        let snaps = a.flush_due(121 * BUCKET_SIZE_US);
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].client_service, "web");
        assert_eq!(snaps[0].server_service, "api");
    }

    #[test]
    fn an_edge_is_in_the_callers_environment_else_the_callees() {
        let a = ServiceGraphAggregator::new();
        let org = Id("o".to_string());
        let ts = TimestampMicros(120 * BUCKET_SIZE_US);

        a.observe_span_in(&org, "t1", "p1", None, "web", "prod", ts, 10_000, false);
        a.observe_span_in(
            &org,
            "t1",
            "c1",
            Some("p1"),
            "api",
            "staging",
            ts,
            5_000,
            false,
        );
        a.observe_span_in(
            &org,
            "t2",
            "c2",
            Some("p2"),
            "api",
            "prod",
            ts,
            5_000,
            false,
        );
        a.observe_span_in(&org, "t2", "p2", None, "cron", "", ts, 10_000, false);

        let mut snaps = a.flush_due(121 * BUCKET_SIZE_US);
        snaps.sort_by(|left, right| left.client_service.cmp(&right.client_service));

        assert_eq!(snaps.len(), 2);
        assert_eq!(
            (
                snaps[0].client_service.as_str(),
                snaps[0].environment.as_str()
            ),
            ("cron", "prod"),
        );
        assert_eq!(
            (
                snaps[1].client_service.as_str(),
                snaps[1].environment.as_str()
            ),
            ("web", "prod"),
        );
    }

    #[test]
    fn observe_skips_intra_service_parent_child() {
        let a = ServiceGraphAggregator::new();
        let org = Id("o".to_string());
        let ts = TimestampMicros(120 * BUCKET_SIZE_US);
        a.observe_span(&org, "trace-a", "p1", None, "web", ts, 10_000, false);
        a.observe_span(&org, "trace-a", "c1", Some("p1"), "web", ts, 5_000, false);
        assert!(
            a.flush_due(121 * BUCKET_SIZE_US).is_empty(),
            "no edge between a parent and child in the same service"
        );
    }

    #[test]
    fn prune_drops_stale_unpaired_spans() {
        let a = ServiceGraphAggregator::new();
        let org = Id("o".to_string());
        let ts = TimestampMicros(0);
        a.observe_span(&org, "trace-a", "c1", Some("p1"), "api", ts, 1_000, false);
        a.prune(i64::MAX); // Clear all unpaired state
        a.observe_span(&org, "trace-a", "p1", None, "web", ts, 1_000, false);
        assert!(
            a.flush_due(BUCKET_SIZE_US).is_empty(),
            "the child was pruned, so the arriving parent must not backfill an edge"
        );
    }

    #[test]
    fn observer_impl_extracts_edges_from_trace_events() {
        use serde_json::json;
        let agg = Arc::new(ServiceGraphAggregator::new());
        let obs = ServiceGraphObserverImpl::new(agg.clone());
        let org = Id("o".to_string());
        let mk = |span: &str, parent: Option<&str>, svc: &str, status: &str| {
            let mut m = json!({
                "trace_id": "trace-a",
                "span_id": span,
                "service.name": svc,
                "duration_ns": 2_000_000u64,
                "status_code": status,
            })
            .as_object()
            .unwrap()
            .clone();
            if let Some(p) = parent {
                m.insert("parent_span_id".into(), json!(p));
            }
            RawEvent {
                timestamp: TimestampMicros(120 * BUCKET_SIZE_US),
                fields: m,
            }
        };
        obs.observe(
            &org,
            &[
                mk("p1", None, "web", "OK"),
                mk("c1", Some("p1"), "api", "ERROR"),
            ],
        );
        let snaps = agg.flush_due(121 * BUCKET_SIZE_US);
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].client_service, "web");
        assert_eq!(snaps[0].server_service, "api");
        assert_eq!(snaps[0].error_count, 1);
        assert_eq!(snaps[0].p95_time, Some(2_000), "2_000_000ns → 2000us");
    }

    #[test]
    fn pairing_isolated_by_trace_id_and_execution_role_is_effective_service() {
        let a = ServiceGraphAggregator::new();
        let org = Id("o".to_string());
        let ts = TimestampMicros(120 * BUCKET_SIZE_US);

        a.observe_span(
            &org,
            "trace-a",
            "child",
            Some("shared-parent"),
            "molesignal-querier",
            ts,
            2_000,
            false,
        );
        a.observe_span(
            &org,
            "trace-b",
            "shared-parent",
            None,
            "molesignal-router",
            ts,
            3_000,
            false,
        );
        assert!(
            a.flush_due(121 * BUCKET_SIZE_US).is_empty(),
            "the same span_id must not pair across traces"
        );

        a.observe_span(
            &org,
            "trace-a",
            "shared-parent",
            None,
            "molesignal-router",
            ts,
            3_000,
            false,
        );
        let snaps = a.flush_due(121 * BUCKET_SIZE_US);
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].client_service, "molesignal-router");
        assert_eq!(snaps[0].server_service, "molesignal-querier");
        assert_eq!(
            effective_service_name(Some("molesignal"), Some("molesignal"), Some("alert")),
            "molesignal-alert"
        );
        assert_eq!(
            effective_service_name(Some("checkout"), None, Some("router")),
            "checkout"
        );
    }
}
