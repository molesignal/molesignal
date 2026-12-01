// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Ranked index over pending traces, so picking the next trace to decide costs only the traces
//! taken, not a scan of every pending trace.

use std::{cmp::Reverse, collections::BinaryHeap};

use super::TraceKey;

/// Stale entries tolerated beyond the live traces before the queue is rebuilt.
const COMPACTION_SLACK: usize = 1_024;

/// Pending traces ordered by rank, lowest first: the deadline for resolving due traces, and
/// (priority, first seen) for choosing pressure victims.
///
/// Entries are never removed in place: a trace decided by another path, or re-ranked (its root
/// span moved the deadline earlier, an error raised its priority), leaves a stale entry behind.
/// Callers check a popped entry against the live trace before acting on it.
pub(super) struct TraceQueue<R: Ord> {
    heap: BinaryHeap<Reverse<(R, TraceKey)>>,
}

impl<R: Ord> Default for TraceQueue<R> {
    fn default() -> Self {
        Self {
            heap: BinaryHeap::new(),
        }
    }
}

impl<R: Ord> TraceQueue<R> {
    pub(super) fn push(&mut self, rank: R, key: TraceKey) {
        self.heap.push(Reverse((rank, key)));
    }

    /// Pops the lowest-ranked entry.
    pub(super) fn pop(&mut self) -> Option<(R, TraceKey)> {
        self.heap.pop().map(|Reverse(entry)| entry)
    }

    /// Pops the lowest-ranked entry if its rank is at or below `limit`.
    pub(super) fn pop_through(&mut self, limit: &R) -> Option<(R, TraceKey)> {
        let Reverse((rank, _)) = self.heap.peek()?;

        if rank > limit {
            return None;
        }

        self.pop()
    }

    /// Whether stale entries outnumber `live` traces by enough to warrant a rebuild. The slack
    /// keeps rebuilds amortised O(1) per pushed entry.
    pub(super) fn needs_compaction(&self, live: usize) -> bool {
        self.heap.len() > live.saturating_mul(2).saturating_add(COMPACTION_SLACK)
    }

    /// Replaces every entry with the given live ranks.
    pub(super) fn rebuild(&mut self, live: impl IntoIterator<Item = (R, TraceKey)>) {
        self.heap = live.into_iter().map(Reverse).collect();
    }

    pub(super) fn clear(&mut self) {
        self.heap.clear();
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.heap.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(trace_id: &str) -> TraceKey {
        TraceKey {
            org_id: "org".into(),
            trace_id: trace_id.into(),
        }
    }

    #[test]
    fn pops_lowest_rank_first_and_respects_the_limit() {
        let mut queue = TraceQueue::default();
        queue.push(300_u64, key("c"));
        queue.push(100, key("a"));
        queue.push(200, key("b"));

        assert_eq!(queue.pop_through(&50), None);
        assert_eq!(queue.pop_through(&250), Some((100, key("a"))));
        assert_eq!(queue.pop_through(&250), Some((200, key("b"))));
        assert_eq!(queue.pop_through(&250), None);
        assert_eq!(queue.pop(), Some((300, key("c"))));
        assert_eq!(queue.pop(), None);
    }

    #[test]
    fn tuple_ranks_order_by_priority_then_age() {
        let mut queue = TraceQueue::default();
        queue.push((1_u8, 10_u64), key("forced"));
        queue.push((0, 30), key("young"));
        queue.push((0, 20), key("old"));

        assert_eq!(queue.pop().map(|(_, key)| key), Some(key("old")));
        assert_eq!(queue.pop().map(|(_, key)| key), Some(key("young")));
        assert_eq!(queue.pop().map(|(_, key)| key), Some(key("forced")));
    }

    #[test]
    fn compaction_waits_for_the_slack() {
        let mut queue = TraceQueue::default();

        for i in 0..COMPACTION_SLACK + 2 {
            queue.push(i as u64, key(&i.to_string()));
        }

        assert!(!queue.needs_compaction(1));
        assert!(queue.needs_compaction(0));

        queue.rebuild([(7, key("live"))]);
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.pop_through(&7), Some((7, key("live"))));
    }
}
