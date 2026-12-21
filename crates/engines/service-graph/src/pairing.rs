// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Finding the parent of each span, whichever of the two arrives first.
//!
//! A trace nearly always arrives whole, so a span and its parent meet within moments. Spans seen
//! and spans waiting are each held to a number: past it the oldest is forgotten, never the newest
//! refused. Refusing new ones would leave every later child without its parent, waiting in vain.

use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

use kernel::{ids::Id, time::TimestampMicros};

/// A span as pairing sees it.
#[derive(Debug, Clone)]
pub(crate) struct PairedSpan {
    pub(crate) service: String,
    pub(crate) environment: String,
    pub(crate) ts: TimestampMicros,
    pub(crate) duration_us: i64,
    pub(crate) is_error: bool,
    /// Wall-clock time (μs) when observed, for [`Pairing::prune`].
    pub(crate) seen_at_us: i64,
}

/// `(org_id, trace_id, span_id)`.
type SpanKey = Arc<(Id, String, String)>;

/// Keys in the order they were added, each with when that was. A key added again, or paired
/// since, leaves its old place behind, which the time tells.
type Order = VecDeque<(i64, SpanKey)>;

pub(crate) struct Pairing {
    limit: usize,
    /// Spans seen, for children that arrive later.
    seen: HashMap<SpanKey, PairedSpan>,
    seen_order: Order,
    /// Children seen before their parent, by the parent's key, oldest first.
    waiting: HashMap<SpanKey, VecDeque<PairedSpan>>,
    waiting_order: Order,
}

impl Pairing {
    /// Remembers at most `limit` spans seen and `limit` spans waiting for their parent.
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            limit,
            seen: HashMap::new(),
            seen_order: Order::new(),
            waiting: HashMap::new(),
            waiting_order: Order::new(),
        }
    }

    /// Takes a span; returns the `(parent, child)` pairs it completes.
    pub(crate) fn observe(
        &mut self,
        org_id: &Id,
        trace_id: &str,
        span_id: &str,
        parent_span_id: Option<&str>,
        span: PairedSpan,
    ) -> Vec<(PairedSpan, PairedSpan)> {
        let key = |id: &str| Arc::new((org_id.clone(), trace_id.to_owned(), id.to_owned()));
        let mut pairs = Vec::new();

        if let Some(parent_id) = parent_span_id.filter(|id| !id.is_empty()) {
            let parent_key = key(parent_id);

            match self.seen.get(&parent_key) {
                Some(parent) => pairs.push((parent.clone(), span.clone())),
                None => {
                    self.waiting_order
                        .push_back((span.seen_at_us, parent_key.clone()));

                    self.waiting
                        .entry(parent_key)
                        .or_default()
                        .push_back(span.clone());
                }
            }
        }

        let own_key = key(span_id);

        if let Some(children) = self.waiting.remove(&own_key) {
            pairs.extend(children.into_iter().map(|child| (span.clone(), child)));
        }

        self.seen_order
            .push_back((span.seen_at_us, own_key.clone()));
        self.seen.insert(own_key, span);

        while self.seen_order.len() > self.limit {
            self.forget_oldest_seen();
        }

        while self.waiting_order.len() > self.limit {
            self.forget_oldest_waiting();
        }

        pairs
    }

    /// Forgets what was observed before `cutoff_us`.
    pub(crate) fn prune(&mut self, cutoff_us: i64) {
        let expired = |order: &Order| order.front().is_some_and(|(at, _)| *at < cutoff_us);

        while expired(&self.seen_order) {
            self.forget_oldest_seen();
        }

        while expired(&self.waiting_order) {
            self.forget_oldest_waiting();
        }

        // Hand memory back once a burst has drained.
        if self.seen.capacity() > 4 * self.seen.len().max(1_024) {
            self.seen.shrink_to_fit();
            self.seen_order.shrink_to_fit();
        }

        if self.waiting.capacity() > 4 * self.waiting.len().max(1_024) {
            self.waiting.shrink_to_fit();
            self.waiting_order.shrink_to_fit();
        }
    }

    fn forget_oldest_seen(&mut self) {
        if let Some((seen_at_us, key)) = self.seen_order.pop_front()
            && self
                .seen
                .get(&key)
                .is_some_and(|span| span.seen_at_us == seen_at_us)
        {
            self.seen.remove(&key);
        }
    }

    fn forget_oldest_waiting(&mut self) {
        let Some((seen_at_us, key)) = self.waiting_order.pop_front() else {
            return;
        };

        let Some(children) = self.waiting.get_mut(&key) else {
            return;
        };

        if children
            .front()
            .is_some_and(|child| child.seen_at_us == seen_at_us)
        {
            children.pop_front();
        }

        if children.is_empty() {
            self.waiting.remove(&key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(seen_at_us: i64) -> PairedSpan {
        PairedSpan {
            service: "api".into(),
            environment: String::new(),
            ts: TimestampMicros(0),
            duration_us: 1,
            is_error: false,
            seen_at_us,
        }
    }

    fn org() -> Id {
        Id("org".into())
    }

    #[test]
    fn every_child_finds_its_parent_long_after_the_limit_was_reached() {
        let mut pairing = Pairing::new(100);

        for trace in 0..10_000 {
            let trace_id = format!("trace-{trace}");
            assert!(
                pairing
                    .observe(&org(), &trace_id, "p", None, span(trace))
                    .is_empty()
            );

            let pairs = pairing.observe(&org(), &trace_id, "c", Some("p"), span(trace));
            assert_eq!(pairs.len(), 1, "trace {trace}");
        }

        assert!(pairing.seen.len() <= 100);
        assert!(pairing.waiting.is_empty());
    }

    #[test]
    fn children_whose_parent_never_comes_stay_within_the_limit() {
        let mut pairing = Pairing::new(100);

        for child in 0..10_000 {
            let id = format!("c{child}");
            // Half of them wait for one parent, the others each for a parent of their own.
            let parent = if child % 2 == 0 {
                "p".to_owned()
            } else {
                format!("p{child}")
            };
            pairing.observe(&org(), "trace", &id, Some(&parent), span(child));
        }

        let waiting: usize = pairing.waiting.values().map(VecDeque::len).sum();
        assert_eq!(waiting, 100);
        assert_eq!(pairing.waiting_order.len(), 100);

        // The newest are the ones kept.
        let pairs = pairing.observe(&org(), "trace", "p", None, span(10_000));
        assert_eq!(pairs.len(), 50);
    }

    #[test]
    fn pruning_forgets_only_what_is_older() {
        let mut pairing = Pairing::new(100);
        pairing.observe(&org(), "a", "c", Some("p"), span(10));
        pairing.observe(&org(), "b", "c", Some("p"), span(20));

        pairing.prune(20);

        assert!(pairing.observe(&org(), "a", "p", None, span(30)).is_empty());
        assert_eq!(pairing.observe(&org(), "b", "p", None, span(30)).len(), 1);
    }
}
