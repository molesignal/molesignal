// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Core of a bounded, deterministic distributed tail-sampler with Trace-ID affinity.
//!
//! This module does no network I/O. The producer transport only needs to send a
//! [`TraceCandidate`] to the node chosen by [`rendezvous_owner`]; within a single synchronous
//! critical section, the owner deduplicates, binds the policy version, aggregates, and decides.
//! All entry points are non-blocking in-memory operations.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use kernel::time::TimestampMicros;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::shared::{
    rendezvous, trace_metrics,
    trace_normalization::{
        CanonicalSpan, PartialReason, SamplingReason, TraceLimits, sanitize_and_limit_span,
    },
};

mod trace_queue;

use trace_queue::TraceQueue;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TraceRuntimePolicy {
    pub version: u64,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_ratio")]
    pub normal_sample_ratio: f64,
    #[serde(default = "default_decision_window_ms")]
    pub decision_window_ms: u64,
    #[serde(default = "default_root_grace_ms")]
    pub root_grace_ms: u64,
    #[serde(default = "default_decision_cache_ms")]
    pub decision_cache_ms: u64,
    #[serde(default = "default_max_traces")]
    pub max_traces: usize,
    #[serde(default = "default_memory_bytes")]
    pub memory_bytes: usize,
    #[serde(default = "default_max_spans")]
    pub max_spans_per_trace: usize,
    #[serde(default)]
    pub slow_thresholds_ms: SlowThresholds,
    #[serde(default)]
    pub route_slow_thresholds_ms: BTreeMap<String, u64>,
    #[serde(default)]
    pub rules: Vec<SamplingRule>,
}

impl Default for TraceRuntimePolicy {
    fn default() -> Self {
        Self {
            version: 1,
            enabled: true,
            normal_sample_ratio: default_ratio(),
            decision_window_ms: default_decision_window_ms(),
            root_grace_ms: default_root_grace_ms(),
            decision_cache_ms: default_decision_cache_ms(),
            max_traces: default_max_traces(),
            memory_bytes: default_memory_bytes(),
            max_spans_per_trace: default_max_spans(),
            slow_thresholds_ms: SlowThresholds::default(),
            route_slow_thresholds_ms: BTreeMap::new(),
            rules: Vec::new(),
        }
    }
}

impl TraceRuntimePolicy {
    pub fn validate(&self) -> Result<(), String> {
        if !self.normal_sample_ratio.is_finite() || !(0.0..=1.0).contains(&self.normal_sample_ratio)
        {
            return Err("normal_sample_ratio must be between 0 and 1".into());
        }

        if !(5_000..=120_000).contains(&self.decision_window_ms) {
            return Err("decision_window_ms must be between 5000 and 120000".into());
        }

        if self.root_grace_ms == 0
            || self.decision_cache_ms < self.decision_window_ms
            || self.max_traces == 0
            || self.memory_bytes == 0
            || self.max_spans_per_trace == 0
        {
            return Err("Trace policy limits and timeouts must be greater than zero".into());
        }

        self.slow_thresholds_ms.validate()?;

        for (route, threshold) in &self.route_slow_thresholds_ms {
            if route.is_empty() || *threshold == 0 {
                return Err("route slow-threshold entries must be non-empty/non-zero".into());
            }
        }

        for rule in &self.rules {
            rule.validate()?;
        }

        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SlowThresholds {
    #[serde(default = "default_http_ms")]
    pub http: u64,
    #[serde(default = "default_query_ms")]
    pub query: u64,
    #[serde(default = "default_intake_ms")]
    pub batch_intake: u64,
    #[serde(default = "default_database_ms")]
    pub database: u64,
    #[serde(default = "default_object_store_ms")]
    pub object_store: u64,
    #[serde(default = "default_external_ms")]
    pub external: u64,
    #[serde(default = "default_background_ms")]
    pub background: u64,
    #[serde(default = "default_http_ms")]
    pub other: u64,
}

impl Default for SlowThresholds {
    fn default() -> Self {
        Self {
            http: default_http_ms(),
            query: default_query_ms(),
            batch_intake: default_intake_ms(),
            database: default_database_ms(),
            object_store: default_object_store_ms(),
            external: default_external_ms(),
            background: default_background_ms(),
            other: default_http_ms(),
        }
    }
}

impl SlowThresholds {
    fn validate(&self) -> Result<(), String> {
        if [
            self.http,
            self.query,
            self.batch_intake,
            self.database,
            self.object_store,
            self.external,
            self.background,
            self.other,
        ]
        .contains(&0)
        {
            return Err("slow thresholds must be greater than zero".into());
        }

        Ok(())
    }

    fn for_span(&self, span: &CanonicalSpan) -> u64 {
        match span_category(span) {
            SpanCategory::Http | SpanCategory::Rpc => self.http,
            SpanCategory::Query => self.query,
            SpanCategory::BatchIntake => self.batch_intake,
            SpanCategory::Database => self.database,
            SpanCategory::ObjectStore => self.object_store,
            SpanCategory::External => self.external,
            SpanCategory::Background => self.background,
            SpanCategory::Other => self.other,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SamplingRule {
    pub name: String,
    #[serde(default)]
    pub service_name: Option<String>,
    #[serde(default)]
    pub route: Option<String>,
    #[serde(default)]
    pub operation: Option<String>,
    #[serde(default)]
    pub minimum_duration_ms: Option<u64>,
    #[serde(default)]
    pub require_error: bool,
    pub action: SamplingRuleAction,
}

impl SamplingRule {
    fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("sampling rule name must not be empty".into());
        }

        if matches!(self.minimum_duration_ms, Some(0)) {
            return Err("sampling rule duration must be non-zero".into());
        }

        if let SamplingRuleAction::Ratio(ratio) = self.action
            && (!ratio.is_finite() || !(0.0..=1.0).contains(&ratio))
        {
            return Err("sampling rule ratio must be between 0 and 1".into());
        }

        Ok(())
    }

    fn matches(&self, span: &CanonicalSpan) -> bool {
        if let Some(service_name) = &self.service_name
            && span
                .resource
                .attributes
                .get("service.name")
                .and_then(Value::as_str)
                != Some(service_name)
        {
            return false;
        }

        if let Some(route) = &self.route
            && span.attributes.get("http.route").and_then(Value::as_str) != Some(route)
        {
            return false;
        }

        if let Some(operation) = &self.operation
            && span.name != *operation
        {
            return false;
        }

        if let Some(duration) = self.minimum_duration_ms
            && span.duration_ns < duration.saturating_mul(1_000_000)
        {
            return false;
        }

        !self.require_error || span_is_error(span)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type", content = "ratio")]
pub enum SamplingRuleAction {
    Keep,
    Drop,
    Ratio(f64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForceKeep {
    None,
    TrustedInternal,
    DebugToken,
}

#[derive(Debug, Clone)]
pub struct TraceCandidate {
    pub org_id: String,
    /// `None` means MoleSignal's own traces, written to `_sys/_molesignal`;
    /// `Some` means the tenant stream of public OTLP.
    pub stream: Option<String>,
    pub span: CanonicalSpan,
    pub force_keep: ForceKeep,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct TraceKey {
    org_id: String,
    trace_id: String,
}

#[derive(Debug, Clone)]
pub struct DecidedTrace {
    pub org_id: String,
    pub stream: Option<String>,
    pub trace_id: String,
    pub policy_version: u64,
    pub kept: bool,
    pub reason: SamplingReason,
    pub spans: Vec<CanonicalSpan>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateDisposition {
    Accepted,
    IdenticalDuplicate,
    ConflictingDuplicate,
    LateKept,
    LateDropped,
}

#[derive(Debug, Default)]
pub struct SamplerOutput {
    pub disposition: Option<CandidateDisposition>,
    pub decided: Vec<DecidedTrace>,
}

#[derive(Debug)]
struct PendingTrace {
    policy: Arc<TraceRuntimePolicy>,
    stream: Option<String>,
    spans: Vec<CanonicalSpan>,
    digests: HashMap<String, [u8; 32]>,
    first_seen_ms: u64,
    root_ended_ms: Option<u64>,
    estimated_bytes: usize,
    force_keep: ForceKeep,
    /// Pressure priority, kept span by span; see [`span_priority`].
    priority: u8,
}

impl PendingTrace {
    fn saw_error(&self) -> bool {
        self.spans.iter().any(span_is_error)
    }

    fn saw_slow(&self) -> bool {
        self.spans
            .iter()
            .any(|span| span_is_slow(span, &self.policy))
    }

    /// Pressure victims go lowest first: normal traces before forced, error or slow ones, then
    /// oldest first.
    fn pressure_rank(&self) -> (u8, u64) {
        (self.priority, self.first_seen_ms)
    }

    /// When the trace is decided: the decision window closes, or the root's grace ends.
    fn due_ms(&self) -> u64 {
        let window_end = self
            .first_seen_ms
            .saturating_add(self.policy.decision_window_ms);

        self.root_ended_ms.map_or(window_end, |root_end| {
            window_end.min(root_end.saturating_add(self.policy.root_grace_ms))
        })
    }
}

/// How often expired cached decisions are swept; lookups ignore expired entries in between.
const DECISION_PURGE_INTERVAL_MS: u64 = 1_000;

#[derive(Debug)]
struct CachedDecision {
    kept: bool,
    stream: Option<String>,
    reason: SamplingReason,
    policy_version: u64,
    expires_at_ms: u64,
    digests: HashMap<String, [u8; 32]>,
}

#[derive(Default)]
struct SamplerState {
    traces: HashMap<TraceKey, PendingTrace>,
    due: TraceQueue<u64>,
    pressure: TraceQueue<(u8, u64)>,
    decisions: HashMap<TraceKey, CachedDecision>,
    last_decision_purge_ms: u64,
    estimated_bytes: usize,
}

impl SamplerState {
    /// Rebuilds a queue once traces decided by other paths have left too many stale entries.
    fn compact_queues(&mut self) {
        let live = self.traces.len();

        if self.due.needs_compaction(live) {
            self.due.rebuild(
                self.traces
                    .iter()
                    .map(|(key, pending)| (pending.due_ms(), key.clone())),
            );
        }

        if self.pressure.needs_compaction(live) {
            self.pressure.rebuild(
                self.traces
                    .iter()
                    .map(|(key, pending)| (pending.pressure_rank(), key.clone())),
            );
        }
    }
}

#[derive(Debug, Default)]
pub struct TailSamplerMetrics {
    pub accepted: AtomicU64,
    pub kept: AtomicU64,
    pub dropped: AtomicU64,
    pub duplicates: AtomicU64,
    pub conflicts: AtomicU64,
    pub late_kept: AtomicU64,
    pub late_dropped: AtomicU64,
    pub pressure_decisions: AtomicU64,
    pub unresolved_loss: AtomicU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TailSamplerMetricSnapshot {
    pub accepted: u64,
    pub kept: u64,
    pub dropped: u64,
    pub duplicates: u64,
    pub conflicts: u64,
    pub late_kept: u64,
    pub late_dropped: u64,
    pub pressure_decisions: u64,
    pub unresolved_loss: u64,
    pub pending_traces: usize,
    pub pending_bytes: usize,
    pub capacity_traces: usize,
    pub capacity_bytes: usize,
}

pub struct TailSampler {
    deployment_force_disabled: bool,
    policy: RwLock<Arc<TraceRuntimePolicy>>,
    state: Mutex<SamplerState>,
    metrics: TailSamplerMetrics,
    span_limits: TraceLimits,
}

impl TailSampler {
    pub fn new(
        policy: TraceRuntimePolicy,
        deployment_force_disabled: bool,
        span_limits: TraceLimits,
    ) -> Result<Self, String> {
        policy.validate()?;

        Ok(Self {
            deployment_force_disabled,
            policy: RwLock::new(Arc::new(policy)),
            state: Mutex::new(SamplerState::default()),
            metrics: TailSamplerMetrics::default(),
            span_limits,
        })
    }

    /// Atomically publishes a new policy; existing traces keep the Arc they were created with.
    pub fn publish_policy(&self, policy: TraceRuntimePolicy) -> Result<(), String> {
        policy.validate()?;
        *self.policy.write() = Arc::new(policy);
        Ok(())
    }

    pub fn active_policy(&self) -> Arc<TraceRuntimePolicy> {
        self.policy.read().clone()
    }

    pub fn deployment_force_disabled(&self) -> bool {
        self.deployment_force_disabled
    }

    pub fn effective_enabled(&self) -> bool {
        !self.deployment_force_disabled && self.policy.read().enabled
    }

    pub fn accept(&self, candidate: TraceCandidate) -> SamplerOutput {
        self.accept_at(candidate, now_millis())
    }

    pub fn accept_at(&self, mut candidate: TraceCandidate, now_ms: u64) -> SamplerOutput {
        sanitize_and_limit_span(&mut candidate.span, self.span_limits);
        trace_metrics::record_spans("candidate", "accepted", 1);

        if candidate.span.partial {
            trace_metrics::record_spans("candidate", "partial", 1);
        }

        let key = TraceKey {
            org_id: candidate.org_id.clone(),
            trace_id: candidate.span.trace_id.clone(),
        };

        let span_id = candidate.span.span_id.clone();
        let digest = candidate.span.content_digest();
        let size = estimated_span_bytes(&candidate.span);
        let mut state = self.state.lock();
        purge_expired_decisions(&mut state, now_ms);
        let mut output = SamplerOutput::default();

        // Expired decisions linger until the next sweep; treat them as absent.
        let cached = state
            .decisions
            .get_mut(&key)
            .filter(|cached| cached.expires_at_ms > now_ms);

        if let Some(cached) = cached {
            output.disposition = Some(match cached.digests.get(&span_id) {
                Some(previous) if previous == &digest => {
                    self.metrics.duplicates.fetch_add(1, Ordering::Relaxed);
                    trace_metrics::record_spans("sampler", "duplicate", 1);
                    CandidateDisposition::IdenticalDuplicate
                }
                Some(_) => {
                    self.metrics.conflicts.fetch_add(1, Ordering::Relaxed);
                    trace_metrics::record_spans("sampler", "conflict", 1);
                    CandidateDisposition::ConflictingDuplicate
                }
                None if cached.kept => {
                    cached.digests.insert(span_id, digest);
                    candidate.span.late = true;
                    candidate.span.sampling_reason = cached.reason;
                    self.metrics.late_kept.fetch_add(1, Ordering::Relaxed);
                    trace_metrics::record_spans("sampler", "late", 1);

                    output.decided.push(DecidedTrace {
                        org_id: key.org_id.clone(),
                        stream: cached.stream.clone(),
                        trace_id: key.trace_id.clone(),
                        policy_version: cached.policy_version,
                        kept: true,
                        reason: cached.reason,
                        spans: vec![candidate.span],
                    });

                    CandidateDisposition::LateKept
                }
                None => {
                    cached.digests.insert(span_id, digest);
                    self.metrics.late_dropped.fetch_add(1, Ordering::Relaxed);
                    trace_metrics::record_spans("sampler", "late", 1);
                    CandidateDisposition::LateDropped
                }
            });

            self.observe_cache(&state);
            return output;
        }

        if let Some(pending) = state.traces.get_mut(&key) {
            if pending.stream != candidate.stream {
                self.metrics.conflicts.fetch_add(1, Ordering::Relaxed);
                output.disposition = Some(CandidateDisposition::ConflictingDuplicate);
                return output;
            }

            let mut rescheduled = None;
            let mut reranked = None;

            output.disposition = Some(match pending.digests.get(&span_id) {
                Some(previous) if previous == &digest => {
                    self.metrics.duplicates.fetch_add(1, Ordering::Relaxed);
                    trace_metrics::record_spans("sampler", "duplicate", 1);
                    CandidateDisposition::IdenticalDuplicate
                }
                Some(_) => {
                    if let Some(original) = pending
                        .spans
                        .iter_mut()
                        .find(|span| span.span_id == span_id)
                    {
                        original.conflict = true;
                    }

                    self.metrics.conflicts.fetch_add(1, Ordering::Relaxed);
                    trace_metrics::record_spans("sampler", "conflict", 1);
                    CandidateDisposition::ConflictingDuplicate
                }
                None => {
                    pending.digests.insert(span_id, digest);
                    pending.estimated_bytes = pending.estimated_bytes.saturating_add(size);
                    pending.force_keep = stronger_force(pending.force_keep, candidate.force_keep);

                    if candidate.span.parent_span_id.is_none() && pending.root_ended_ms.is_none() {
                        pending.root_ended_ms = Some(now_ms);
                        rescheduled = Some(pending.due_ms());
                    }

                    let priority =
                        span_priority(&pending.policy, pending.force_keep, &candidate.span);

                    if priority > pending.priority {
                        pending.priority = priority;
                        reranked = Some(pending.pressure_rank());
                    }

                    pending.spans.push(candidate.span);
                    state.estimated_bytes = state.estimated_bytes.saturating_add(size);
                    self.metrics.accepted.fetch_add(1, Ordering::Relaxed);
                    CandidateDisposition::Accepted
                }
            });

            // A root moves the deadline earlier and an error or slow span raises the priority;
            // the old entries go stale.
            if let Some(due_ms) = rescheduled {
                state.due.push(due_ms, key.clone());
            }

            if let Some(rank) = reranked {
                state.pressure.push(rank, key);
            }
        } else {
            let policy = self.policy.read().clone();
            let priority = span_priority(&policy, candidate.force_keep, &candidate.span);

            let mut pending = PendingTrace {
                policy,
                stream: candidate.stream,
                spans: vec![candidate.span],
                digests: HashMap::from([(span_id, digest)]),
                first_seen_ms: now_ms,
                root_ended_ms: None,
                estimated_bytes: size,
                force_keep: candidate.force_keep,
                priority,
            };

            if pending.spans[0].parent_span_id.is_none() {
                pending.root_ended_ms = Some(now_ms);
            }

            state.estimated_bytes = state.estimated_bytes.saturating_add(size);
            state.due.push(pending.due_ms(), key.clone());
            state.pressure.push(pending.pressure_rank(), key.clone());
            state.traces.insert(key, pending);
            self.metrics.accepted.fetch_add(1, Ordering::Relaxed);
            output.disposition = Some(CandidateDisposition::Accepted);
        }

        self.resolve_pressure(&mut state, now_ms, &mut output.decided);
        self.resolve_due(&mut state, now_ms, &mut output.decided);
        state.compact_queues();
        self.observe_cache(&state);
        output
    }

    pub fn tick(&self) -> Vec<DecidedTrace> {
        self.tick_at(now_millis())
    }

    pub fn tick_at(&self, now_ms: u64) -> Vec<DecidedTrace> {
        let mut state = self.state.lock();
        purge_expired_decisions(&mut state, now_ms);
        let mut decided = Vec::new();
        self.resolve_due(&mut state, now_ms, &mut decided);
        state.compact_queues();
        self.observe_cache(&state);
        decided
    }

    pub fn flush(&self) -> Vec<DecidedTrace> {
        let mut state = self.state.lock();
        let keys: Vec<_> = state.traces.keys().cloned().collect();
        let now_ms = now_millis();

        let decided = keys
            .into_iter()
            .filter_map(|key| {
                remove_and_decide(
                    &mut state,
                    &key,
                    now_ms,
                    None,
                    self.deployment_force_disabled,
                    &self.metrics,
                )
            })
            .collect();

        state.due.clear();
        state.pressure.clear();
        self.observe_cache(&state);
        decided
    }

    /// Owner exit/crash estimate: does not replicate or write the trace WAL, and explicitly
    /// drops one window's unresolved volume.
    pub fn abandon_unresolved(&self) -> usize {
        let mut state = self.state.lock();
        let count = state.traces.len();
        state.traces.clear();
        state.due.clear();
        state.pressure.clear();
        state.estimated_bytes = 0;

        self.metrics
            .unresolved_loss
            .fetch_add(count as u64, Ordering::Relaxed);

        self.observe_cache(&state);
        count
    }

    pub fn metrics(&self) -> TailSamplerMetricSnapshot {
        let state = self.state.lock();
        let policy = self.policy.read();

        trace_metrics::set_tail_cache(
            state.traces.len(),
            state.estimated_bytes,
            policy.max_traces,
            policy.memory_bytes,
        );

        TailSamplerMetricSnapshot {
            accepted: self.metrics.accepted.load(Ordering::Relaxed),
            kept: self.metrics.kept.load(Ordering::Relaxed),
            dropped: self.metrics.dropped.load(Ordering::Relaxed),
            duplicates: self.metrics.duplicates.load(Ordering::Relaxed),
            conflicts: self.metrics.conflicts.load(Ordering::Relaxed),
            late_kept: self.metrics.late_kept.load(Ordering::Relaxed),
            late_dropped: self.metrics.late_dropped.load(Ordering::Relaxed),
            pressure_decisions: self.metrics.pressure_decisions.load(Ordering::Relaxed),
            unresolved_loss: self.metrics.unresolved_loss.load(Ordering::Relaxed),
            pending_traces: state.traces.len(),
            pending_bytes: state.estimated_bytes,
            capacity_traces: policy.max_traces,
            capacity_bytes: policy.memory_bytes,
        }
    }

    fn observe_cache(&self, state: &SamplerState) {
        let policy = self.policy.read();

        trace_metrics::set_tail_cache(
            state.traces.len(),
            state.estimated_bytes,
            policy.max_traces,
            policy.memory_bytes,
        );
    }

    fn resolve_due(&self, state: &mut SamplerState, now_ms: u64, output: &mut Vec<DecidedTrace>) {
        while let Some((_, key)) = state.due.pop_through(&now_ms) {
            // Skip stale entries: the trace was already decided or rescheduled earlier.
            let due = state
                .traces
                .get(&key)
                .is_some_and(|pending| pending.due_ms() <= now_ms);

            if !due {
                continue;
            }

            output.extend(remove_and_decide(
                state,
                &key,
                now_ms,
                None,
                self.deployment_force_disabled,
                &self.metrics,
            ));
        }
    }

    fn resolve_pressure(
        &self,
        state: &mut SamplerState,
        now_ms: u64,
        output: &mut Vec<DecidedTrace>,
    ) {
        loop {
            let active = self.policy.read();
            let over = state.traces.len() > active.max_traces
                || state.estimated_bytes > active.memory_bytes;
            drop(active);

            if !over {
                break;
            }

            let Some((rank, key)) = state.pressure.pop() else {
                break;
            };

            // Skip stale entries: the trace was already decided or its priority rose since.
            let current = state
                .traces
                .get(&key)
                .is_some_and(|pending| pending.pressure_rank() == rank);

            if !current {
                continue;
            }

            let (priority, _) = rank;
            let override_reason = (priority == 0).then_some(SamplingReason::PressureRatio);

            if let Some(decided) = remove_and_decide(
                state,
                &key,
                now_ms,
                override_reason,
                self.deployment_force_disabled,
                &self.metrics,
            ) {
                self.metrics
                    .pressure_decisions
                    .fetch_add(1, Ordering::Relaxed);

                output.push(decided);
            }
        }
    }
}

fn remove_and_decide(
    state: &mut SamplerState,
    key: &TraceKey,
    now_ms: u64,
    override_reason: Option<SamplingReason>,
    deployment_force_disabled: bool,
    metrics: &TailSamplerMetrics,
) -> Option<DecidedTrace> {
    let mut pending = state.traces.remove(key)?;
    let span_count = pending.spans.len() as u64;
    let decision_latency =
        std::time::Duration::from_millis(now_ms.saturating_sub(pending.first_seen_ms));

    state.estimated_bytes = state
        .estimated_bytes
        .saturating_sub(pending.estimated_bytes);

    let (kept, mut reason) = decide(&pending, deployment_force_disabled);

    let kept = if override_reason == Some(SamplingReason::PressureRatio) {
        deterministic_keep(&key.trace_id, pending.policy.normal_sample_ratio)
    } else {
        kept
    };

    if override_reason == Some(SamplingReason::PressureRatio) {
        reason = if kept {
            SamplingReason::PressureRatio
        } else {
            SamplingReason::PressureDrop
        };
    }

    if kept {
        enforce_span_cap(&mut pending.spans, pending.policy.max_spans_per_trace);

        for span in &mut pending.spans {
            span.sampling_reason = reason;
        }

        metrics.kept.fetch_add(1, Ordering::Relaxed);
    } else {
        pending.spans.clear();
        metrics.dropped.fetch_add(1, Ordering::Relaxed);
    }

    trace_metrics::record_decision(kept, reason.as_str(), span_count, decision_latency);

    state.decisions.insert(
        key.clone(),
        CachedDecision {
            kept,
            stream: pending.stream.clone(),
            reason,
            policy_version: pending.policy.version,
            expires_at_ms: now_ms.saturating_add(pending.policy.decision_cache_ms),
            digests: pending.digests,
        },
    );

    Some(DecidedTrace {
        org_id: key.org_id.clone(),
        stream: pending.stream,
        trace_id: key.trace_id.clone(),
        policy_version: pending.policy.version,
        kept,
        reason,
        spans: pending.spans,
    })
}

fn decide(pending: &PendingTrace, deployment_force_disabled: bool) -> (bool, SamplingReason) {
    if deployment_force_disabled || !pending.policy.enabled {
        return (false, SamplingReason::Disabled);
    }

    match pending.force_keep {
        ForceKeep::TrustedInternal => return (true, SamplingReason::TrustedForced),
        ForceKeep::DebugToken => return (true, SamplingReason::DebugForced),
        ForceKeep::None => {}
    }

    if pending.saw_error() {
        return (true, SamplingReason::Error);
    }

    if pending.saw_slow() {
        return (true, SamplingReason::Slow);
    }

    for rule in &pending.policy.rules {
        if pending.spans.iter().any(|span| rule.matches(span)) {
            return match rule.action {
                SamplingRuleAction::Keep => (true, SamplingReason::Rule),
                SamplingRuleAction::Drop => (false, SamplingReason::Rule),
                SamplingRuleAction::Ratio(ratio) => (
                    deterministic_keep(&pending.spans[0].trace_id, ratio),
                    SamplingReason::Rule,
                ),
            };
        }
    }

    (
        deterministic_keep(
            &pending.spans[0].trace_id,
            pending.policy.normal_sample_ratio,
        ),
        SamplingReason::Ratio,
    )
}

/// 1 once a trace is forced or holds an error or slow span, else 0. A trace's priority only
/// rises, so the highest value over its spans is its priority.
fn span_priority(policy: &TraceRuntimePolicy, force_keep: ForceKeep, span: &CanonicalSpan) -> u8 {
    let raised = force_keep != ForceKeep::None || span_is_error(span) || span_is_slow(span, policy);

    u8::from(raised)
}

fn span_is_error(span: &CanonicalSpan) -> bool {
    span.status_code.eq_ignore_ascii_case("error")
        || span.attributes.contains_key("error.type")
        || span.attributes.get("error").and_then(Value::as_bool) == Some(true)
}

fn span_is_slow(span: &CanonicalSpan, policy: &TraceRuntimePolicy) -> bool {
    let route_override = span
        .attributes
        .get("http.route")
        .and_then(Value::as_str)
        .and_then(|route| policy.route_slow_thresholds_ms.get(route))
        .copied();

    let threshold_ms = route_override.unwrap_or_else(|| policy.slow_thresholds_ms.for_span(span));
    span.duration_ns >= threshold_ms.saturating_mul(1_000_000)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpanCategory {
    Http,
    Rpc,
    Query,
    BatchIntake,
    Database,
    ObjectStore,
    External,
    Background,
    Other,
}

fn span_category(span: &CanonicalSpan) -> SpanCategory {
    match span
        .attributes
        .get("molesignal.span.category")
        .and_then(Value::as_str)
    {
        Some("http") => SpanCategory::Http,
        Some("rpc") => SpanCategory::Rpc,
        Some("query") => SpanCategory::Query,
        Some("batch_intake") => SpanCategory::BatchIntake,
        Some("database") => SpanCategory::Database,
        Some("object_store") => SpanCategory::ObjectStore,
        Some("external") => SpanCategory::External,
        Some("background") => SpanCategory::Background,
        _ if span.attributes.contains_key("db.system")
            || span.attributes.contains_key("db.system.name") =>
        {
            SpanCategory::Database
        }
        _ if span.attributes.contains_key("molesignal.object.operation")
            || span.name.starts_with("object_store.") =>
        {
            SpanCategory::ObjectStore
        }
        _ if span.attributes.contains_key("http.route") => SpanCategory::Http,
        _ if span.attributes.contains_key("rpc.system") => SpanCategory::Rpc,
        _ => SpanCategory::Other,
    }
}

fn enforce_span_cap(spans: &mut Vec<CanonicalSpan>, cap: usize) {
    if spans.len() <= cap {
        return;
    }

    spans.sort_by_key(|span| {
        (
            Reverse(span_is_error(span)),
            Reverse(span.duration_ns),
            span.start_time_unix_nano,
        )
    });

    let real_cap = cap.saturating_sub(1);
    let excess = spans.split_off(real_cap);
    let aggregate_count = excess.len();

    let aggregate_duration = excess
        .iter()
        .fold(0_u64, |total, span| total.saturating_add(span.duration_ns));

    let mut operation_counts: BTreeMap<String, u64> = BTreeMap::new();

    for span in &excess {
        *operation_counts.entry(span.name.clone()).or_default() += 1;
    }

    let template = excess.first().expect("excess is non-empty");

    let mut aggregate = CanonicalSpan::new(
        template.trace_id.clone(),
        hex::encode(&blake3::hash(template.trace_id.as_bytes()).as_bytes()[..8]),
        "molesignal.trace.excess".into(),
        0,
        excess
            .iter()
            .map(|span| span.start_time_unix_nano)
            .min()
            .unwrap_or(0),
        excess
            .iter()
            .map(|span| span.end_time_unix_nano)
            .max()
            .unwrap_or(0),
    );

    aggregate.duration_ns = aggregate_duration;

    aggregate.attributes.insert(
        "molesignal.trace.excess_span_count".into(),
        json!(aggregate_count),
    );

    aggregate.attributes.insert(
        "molesignal.trace.excess_duration_ns".into(),
        json!(aggregate_duration),
    );

    aggregate.attributes.insert(
        "molesignal.trace.excess_operation_counts".into(),
        serde_json::to_value(operation_counts).unwrap_or(Value::Null),
    );

    aggregate.mark_partial(PartialReason::SpanLimit);

    for span in spans.iter_mut() {
        span.mark_partial(PartialReason::SpanLimit);
    }

    spans.push(aggregate);
}

/// Sweeps expired decisions at most once per [`DECISION_PURGE_INTERVAL_MS`], so accepting a span
/// does not walk the whole decision cache. A clock that steps backwards also triggers a sweep.
fn purge_expired_decisions(state: &mut SamplerState, now_ms: u64) {
    if now_ms.abs_diff(state.last_decision_purge_ms) < DECISION_PURGE_INTERVAL_MS {
        return;
    }

    state.last_decision_purge_ms = now_ms;
    state
        .decisions
        .retain(|_, decision| decision.expires_at_ms > now_ms);

    // `retain` walks the whole capacity, so hand memory back once a burst has drained.
    if state.decisions.capacity() > 4 * state.decisions.len().max(1_024) {
        state.decisions.shrink_to_fit();
    }
}

fn estimated_span_bytes(span: &CanonicalSpan) -> usize {
    serde_json::to_vec(span).map_or(512, |bytes| bytes.len().max(128))
}

fn stronger_force(left: ForceKeep, right: ForceKeep) -> ForceKeep {
    match (left, right) {
        (ForceKeep::DebugToken, _) | (_, ForceKeep::DebugToken) => ForceKeep::DebugToken,
        (ForceKeep::TrustedInternal, _) | (_, ForceKeep::TrustedInternal) => {
            ForceKeep::TrustedInternal
        }
        _ => ForceKeep::None,
    }
}

pub fn deterministic_keep(trace_id: &str, ratio: f64) -> bool {
    if ratio <= 0.0 {
        return false;
    }

    if ratio >= 1.0 {
        return true;
    }

    let digest = blake3::hash(trace_id.as_bytes());
    let value = u64::from_be_bytes(digest.as_bytes()[..8].try_into().unwrap());
    (value as f64) / (u64::MAX as f64) < ratio
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SamplerNode {
    pub node_id: String,
    pub endpoint: String,
    pub healthy: bool,
}

/// Highest-random-weight rendezvous hashing; unrelated to the `(org_id, stream)` WAL sharding.
pub fn rendezvous_owner<'a>(trace_id: &str, nodes: &'a [SamplerNode]) -> Option<&'a SamplerNode> {
    nodes
        .iter()
        .filter(|node| node.healthy)
        .max_by_key(|node| rendezvous::weight(trace_id, &node.node_id))
}

fn now_millis() -> u64 {
    (TimestampMicros::now().0.max(0) as u64) / 1_000
}

fn default_true() -> bool {
    true
}

fn default_ratio() -> f64 {
    0.1
}

fn default_decision_window_ms() -> u64 {
    30_000
}

fn default_root_grace_ms() -> u64 {
    1_000
}

fn default_decision_cache_ms() -> u64 {
    300_000
}

fn default_max_traces() -> usize {
    10_000
}

fn default_memory_bytes() -> usize {
    256 * 1024 * 1024
}

fn default_max_spans() -> usize {
    1_000
}

fn default_http_ms() -> u64 {
    1_000
}

fn default_query_ms() -> u64 {
    5_000
}

fn default_intake_ms() -> u64 {
    2_000
}

fn default_database_ms() -> u64 {
    200
}

fn default_object_store_ms() -> u64 {
    500
}

fn default_external_ms() -> u64 {
    1_000
}

fn default_background_ms() -> u64 {
    30_000
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::shared::trace_fixtures;

    fn policy(ratio: f64) -> TraceRuntimePolicy {
        TraceRuntimePolicy {
            normal_sample_ratio: ratio,
            decision_window_ms: 5_000,
            root_grace_ms: 1_000,
            decision_cache_ms: 10_000,
            ..TraceRuntimePolicy::default()
        }
    }

    fn sampler(ratio: f64) -> TailSampler {
        TailSampler::new(policy(ratio), false, TraceLimits::default()).unwrap()
    }

    fn candidate(span: CanonicalSpan) -> TraceCandidate {
        TraceCandidate {
            org_id: "org".into(),
            stream: None,
            span,
            force_keep: ForceKeep::None,
        }
    }

    fn root_candidate(trace_id: &str) -> TraceCandidate {
        let mut span = trace_fixtures::canonical_http_trace().remove(0);
        span.trace_id = trace_id.into();
        candidate(span)
    }

    fn cached_decisions(sampler: &TailSampler) -> usize {
        sampler.state.lock().decisions.len()
    }

    #[test]
    fn rendezvous_affinity_is_stable_and_distributed() {
        let nodes = vec![
            SamplerNode {
                node_id: "a".into(),
                endpoint: "a:1".into(),
                healthy: true,
            },
            SamplerNode {
                node_id: "b".into(),
                endpoint: "b:1".into(),
                healthy: true,
            },
            SamplerNode {
                node_id: "c".into(),
                endpoint: "c:1".into(),
                healthy: true,
            },
        ];
        let first = rendezvous_owner("trace-1", &nodes).unwrap().node_id.clone();
        assert_eq!(rendezvous_owner("trace-1", &nodes).unwrap().node_id, first);
        let owners: std::collections::HashSet<_> = (0..100)
            .map(|i| {
                rendezvous_owner(&format!("trace-{i}"), &nodes)
                    .unwrap()
                    .node_id
                    .clone()
            })
            .collect();
        assert!(owners.len() > 1);
    }

    #[test]
    fn rendezvous_owner_matches_the_shared_hash_and_skips_unhealthy_nodes() {
        let node = |node_id: &str, healthy| SamplerNode {
            node_id: node_id.into(),
            endpoint: format!("{node_id}:1"),
            healthy,
        };
        let nodes = vec![node("a", true), node("b", false), node("c", true)];
        for i in 0..100 {
            let trace_id = format!("trace-{i}");
            assert_eq!(
                rendezvous_owner(&trace_id, &nodes).map(|node| node.node_id.as_str()),
                rendezvous::owner(&trace_id, ["a", "c"])
            );
        }
    }

    #[test]
    fn decision_order_is_force_error_slow_rule_ratio() {
        let sampler_instance = sampler(0.0);

        let mut forced = trace_fixtures::canonical_http_trace().remove(0);
        forced.status_code = "ERROR".into();
        let mut forced_candidate = candidate(forced);
        forced_candidate.force_keep = ForceKeep::TrustedInternal;
        sampler_instance.accept_at(forced_candidate, 0);
        let decided = sampler_instance.tick_at(1_000);
        assert_eq!(decided[0].reason, SamplingReason::TrustedForced);

        let sampler_instance = sampler(0.0);
        let error = trace_fixtures::canonical_error_trace().remove(0);
        sampler_instance.accept_at(candidate(error), 0);
        let decided = sampler_instance.tick_at(1_000);
        assert_eq!(decided[0].reason, SamplingReason::Error);

        let sampler_instance = sampler(0.0);
        let slow = trace_fixtures::canonical_slow_trace().remove(0);
        sampler_instance.accept_at(candidate(slow), 0);
        let decided = sampler_instance.tick_at(1_000);
        assert_eq!(decided[0].reason, SamplingReason::Slow);
    }

    #[test]
    fn deterministic_ratio_is_stable() {
        for ratio in [0.0, 0.1, 0.5, 1.0] {
            assert_eq!(
                deterministic_keep("0123456789abcdef0123456789abcdef", ratio),
                deterministic_keep("0123456789abcdef0123456789abcdef", ratio)
            );
        }
    }

    #[test]
    fn root_grace_and_policy_binding_are_deterministic() {
        let sampler = sampler(1.0);
        let root = trace_fixtures::canonical_http_trace().remove(0);
        let trace_id = root.trace_id.clone();
        sampler.accept_at(candidate(root), 100);
        let mut next = policy(0.0);
        next.version = 2;
        sampler.publish_policy(next).unwrap();
        assert!(sampler.tick_at(1_099).is_empty());
        let decided = sampler.tick_at(1_100);
        assert!(decided[0].kept);
        assert_eq!(decided[0].policy_version, 1);

        let mut new_root = trace_fixtures::canonical_http_trace().remove(0);
        new_root.trace_id = format!("f{}", &trace_id[1..]);
        sampler.accept_at(candidate(new_root), 2_000);
        let decided = sampler.tick_at(3_000);
        assert!(!decided[0].kept);
        assert_eq!(decided[0].policy_version, 2);
    }

    #[test]
    fn duplicate_conflict_and_late_drop_are_separate() {
        let sampler = sampler(0.0);
        let span = trace_fixtures::canonical_http_trace().remove(0);
        assert_eq!(
            sampler.accept_at(candidate(span.clone()), 0).disposition,
            Some(CandidateDisposition::Accepted)
        );
        assert_eq!(
            sampler.accept_at(candidate(span.clone()), 10).disposition,
            Some(CandidateDisposition::IdenticalDuplicate)
        );
        let mut conflict = span.clone();
        conflict.name = "changed".into();
        assert_eq!(
            sampler.accept_at(candidate(conflict), 20).disposition,
            Some(CandidateDisposition::ConflictingDuplicate)
        );
        sampler.tick_at(1_000);
        let mut late = span;
        late.span_id = "ffffffffffffffff".into();
        assert_eq!(
            sampler.accept_at(candidate(late), 1_100).disposition,
            Some(CandidateDisposition::LateDropped)
        );
    }

    #[test]
    fn span_cap_keeps_error_and_aggregates_excess() {
        let mut policy = policy(1.0);
        policy.max_spans_per_trace = 3;
        let sampler = TailSampler::new(policy, false, TraceLimits::default()).unwrap();
        let mut spans = trace_fixtures::canonical_high_fanout_trace(12);
        spans[8].status_code = "ERROR".into();
        for span in spans {
            sampler.accept_at(candidate(span), 0);
        }
        let decided = sampler.tick_at(1_000);
        assert_eq!(decided[0].spans.len(), 3);
        assert!(decided[0].spans.iter().any(span_is_error));
        let aggregate = decided[0]
            .spans
            .iter()
            .find(|span| span.name == "molesignal.trace.excess")
            .unwrap();
        assert!(
            aggregate
                .partial_reasons
                .contains(&PartialReason::SpanLimit)
        );
    }

    #[test]
    fn pressure_decides_normal_trace_without_blocking_error_trace() {
        let mut policy = policy(0.0);
        policy.max_traces = 1;
        let sampler = TailSampler::new(policy, false, TraceLimits::default()).unwrap();
        let normal = trace_fixtures::canonical_http_trace().remove(0);
        sampler.accept_at(candidate(normal), 0);
        let error = trace_fixtures::canonical_error_trace().remove(0);
        let output = sampler.accept_at(candidate(error), 1);
        assert!(
            output
                .decided
                .iter()
                .any(|trace| trace.reason == SamplingReason::PressureDrop)
        );
        assert_eq!(sampler.metrics().pending_traces, 1);
    }

    #[test]
    fn child_slow_span_keeps_whole_trace() {
        let sampler = sampler(0.0);
        let mut spans = trace_fixtures::canonical_http_trace();
        let mut child = spans[0].clone();
        child.span_id = "2222222222222222".into();
        child.parent_span_id = Some(spans[0].span_id.clone());
        child.duration_ns = 2_000_000_000;
        child
            .attributes
            .insert("molesignal.span.category".into(), json!("object_store"));
        spans.push(child);
        for span in spans {
            sampler.accept_at(candidate(span), 0);
        }
        let decided = sampler.tick_at(1_000);
        assert_eq!(decided[0].reason, SamplingReason::Slow);
        assert_eq!(decided[0].spans.len(), 3);
    }

    #[test]
    fn deployment_force_disable_wins_over_debug_force() {
        let sampler = TailSampler::new(policy(1.0), true, TraceLimits::default()).unwrap();
        let mut candidate = candidate(trace_fixtures::canonical_error_trace().remove(0));
        candidate.force_keep = ForceKeep::DebugToken;
        sampler.accept_at(candidate, 0);
        let decided = sampler.tick_at(1_000);
        assert!(!decided[0].kept);
        assert_eq!(decided[0].reason, SamplingReason::Disabled);
    }

    #[test]
    fn owner_loss_reports_unresolved_estimate() {
        let sampler = sampler(1.0);
        sampler.accept_at(
            candidate(trace_fixtures::canonical_http_trace().remove(0)),
            0,
        );
        assert_eq!(sampler.abandon_unresolved(), 1);
        assert_eq!(sampler.metrics().unresolved_loss, 1);
    }

    #[test]
    fn expired_decision_is_not_hit_before_the_sweep() {
        let sampler = sampler(0.0);
        let span = trace_fixtures::canonical_http_trace().remove(0);
        sampler.accept_at(candidate(span.clone()), 0);
        sampler.tick_at(1_000);
        assert_eq!(cached_decisions(&sampler), 1);

        // The decision expires at 11_000; the sweep at 10_500 keeps it and the next one is due at
        // 11_500, so at 11_000 the entry is still cached but must not be hit.
        sampler.tick_at(10_500);
        let mut late = span;
        late.span_id = "ffffffffffffffff".into();
        assert_eq!(
            sampler.accept_at(candidate(late), 11_000).disposition,
            Some(CandidateDisposition::Accepted)
        );
        assert_eq!(cached_decisions(&sampler), 1);
        assert_eq!(sampler.metrics().late_dropped, 0);
    }

    #[test]
    fn expired_decisions_are_swept_once_per_interval() {
        let sampler = sampler(0.0);
        sampler.accept_at(root_candidate(&"a".repeat(32)), 0);
        sampler.tick_at(1_000);
        assert_eq!(cached_decisions(&sampler), 1);

        // Sweep at 10_500 while the decision (expiring at 11_000) is still live.
        sampler.tick_at(10_500);
        assert_eq!(cached_decisions(&sampler), 1);

        // Accepting spans inside the interval does not sweep, even though the decision expired.
        sampler.accept_at(root_candidate(&"b".repeat(32)), 11_200);
        assert_eq!(cached_decisions(&sampler), 1);

        sampler.accept_at(root_candidate(&"c".repeat(32)), 11_500);
        assert_eq!(cached_decisions(&sampler), 0);
    }

    #[test]
    fn late_root_moves_the_deadline_earlier() {
        let sampler = sampler(1.0);
        let root = trace_fixtures::canonical_http_trace().remove(0);
        let mut child = root.clone();
        child.span_id = "2222222222222222".into();
        child.parent_span_id = Some(root.span_id.clone());

        // The child alone is due when the window closes at 5_000; the root at 100 pulls the
        // deadline to 1_100 and leaves the 5_000 entry stale.
        sampler.accept_at(candidate(child), 0);
        sampler.accept_at(candidate(root), 100);
        assert!(sampler.tick_at(1_099).is_empty());

        let decided = sampler.tick_at(1_100);
        assert_eq!(decided.len(), 1);
        assert_eq!(decided[0].spans.len(), 2);
        assert!(sampler.tick_at(5_000).is_empty());
        assert_eq!(sampler.state.lock().due.len(), 0);
    }

    #[test]
    fn pressure_decisions_do_not_pile_up_stale_entries() {
        let mut policy = policy(0.0);
        policy.max_traces = 1;
        let sampler = TailSampler::new(policy, false, TraceLimits::default()).unwrap();

        // Each accept pushes the previous trace out under pressure, leaving its deadline stale.
        for i in 0..3_000_u64 {
            sampler.accept_at(root_candidate(&format!("{i:032x}")), i / 10);
        }

        let state = sampler.state.lock();
        assert_eq!(state.traces.len(), 1);
        assert!(!state.due.needs_compaction(state.traces.len()));
        assert!(!state.pressure.needs_compaction(state.traces.len()));
    }

    #[test]
    fn late_error_span_protects_the_trace_from_pressure() {
        let mut policy = policy(0.0);
        policy.max_traces = 1;
        let sampler = TailSampler::new(policy, false, TraceLimits::default()).unwrap();
        let older = "a".repeat(32);
        let newer = "b".repeat(32);

        // The older trace starts normal and turns into an error trace at 1.
        let root = root_candidate(&older).span;
        let mut error = root.clone();
        error.span_id = "2222222222222222".into();
        error.parent_span_id = Some(root.span_id.clone());
        error.status_code = "ERROR".into();
        sampler.accept_at(candidate(root), 0);
        sampler.accept_at(candidate(error), 1);

        // Its stale normal-priority entry is the oldest, but the newer normal trace goes first.
        let output = sampler.accept_at(root_candidate(&newer), 2);
        assert_eq!(output.decided.len(), 1);
        assert_eq!(output.decided[0].trace_id, newer);
        assert_eq!(output.decided[0].reason, SamplingReason::PressureDrop);

        let state = sampler.state.lock();
        assert_eq!(state.traces.len(), 1);
        assert!(state.traces.keys().all(|key| key.trace_id == older));
    }
}
