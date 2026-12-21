// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Decisions of traces already decided, kept for a while so that a span arriving late follows its
//! trace and a span sent again is told from a new one.
//!
//! A busy node decides thousands of traces a second and keeps each for minutes, so this holds far
//! more spans than the pending traces do. An entry is therefore small, a span taking the
//! [`SpanMark`] of 16 bytes, and the cache is held to a number of bytes: past it the oldest
//! decisions go before their time. A span of a trace forgotten that way starts the trace anew, and
//! the ratio decides it the same way, since it depends on the trace id alone.

use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

use super::{SamplingReason, TraceKey};

/// A trace, by the hash of its organization and trace id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct DecisionKey(u128);

impl From<&TraceKey> for DecisionKey {
    fn from(key: &TraceKey) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&(key.org_id.len() as u64).to_le_bytes());
        hasher.update(key.org_id.as_bytes());
        hasher.update(key.trace_id.as_bytes());

        let mut half = [0; 16];
        half.copy_from_slice(&hasher.finalize().as_bytes()[..16]);
        Self(u128::from_le_bytes(half))
    }
}

/// A span's id and the start of its content digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SpanMark {
    span: u64,
    digest: u64,
}

impl SpanMark {
    pub(super) fn new(span_id: &str, digest: &[u8; 32]) -> Self {
        Self {
            span: span_number(span_id),
            digest: leading_u64(digest),
        }
    }

    pub(super) fn span(self) -> u64 {
        self.span
    }
}

/// A span id is 8 bytes in hexadecimal, so its number is the id itself; anything else is hashed.
fn span_number(span_id: &str) -> u64 {
    let hexadecimal = span_id.len() == 16 && span_id.bytes().all(|byte| byte.is_ascii_hexdigit());

    if hexadecimal && let Ok(number) = u64::from_str_radix(span_id, 16) {
        return number;
    }

    leading_u64(blake3::hash(span_id.as_bytes()).as_bytes())
}

fn leading_u64(hash: &[u8; 32]) -> u64 {
    let mut start = [0; 8];
    start.copy_from_slice(&hash[..8]);
    u64::from_be_bytes(start)
}

/// What was decided for a trace.
#[derive(Debug, Clone)]
pub(super) struct Decision {
    pub(super) kept: bool,
    pub(super) stream: Option<Arc<str>>,
    pub(super) reason: SamplingReason,
    pub(super) policy_version: u64,
    pub(super) expires_at_ms: u64,
}

/// How a span compares with those its decided trace already had.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Seen {
    Identical,
    Conflicting,
    /// Not seen before; it is remembered now.
    New,
}

struct Entry {
    decision: Decision,
    /// The trace's spans, sorted by id.
    spans: Vec<SpanMark>,
}

impl Entry {
    fn bytes(&self) -> usize {
        ENTRY_BYTES
            + self.spans.capacity() * size_of::<SpanMark>()
            + self
                .decision
                .stream
                .as_ref()
                .map_or(0, |stream| stream.len() + 2 * size_of::<usize>())
    }
}

/// An entry's own share of the map and of the expiry order. Both grow by doubling, so up to half
/// of their slots are empty.
const ENTRY_BYTES: usize =
    2 * (size_of::<(DecisionKey, Entry)>() + size_of::<(u64, DecisionKey)>());

#[derive(Default)]
pub(super) struct DecisionCache {
    entries: HashMap<DecisionKey, Entry>,
    /// Entries in the order they were made, each with its expiry. An entry decided again since
    /// leaves its old place behind, which its expiry tells.
    order: VecDeque<(u64, DecisionKey)>,
    bytes: usize,
}

impl DecisionCache {
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Memory the cache takes, about.
    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }

    /// The live decision of `key`, and how the span of `mark` compares with the trace's others.
    pub(super) fn follow(
        &mut self,
        key: &TraceKey,
        mark: SpanMark,
        now_ms: u64,
    ) -> Option<(Decision, Seen)> {
        let entry = self
            .entries
            .get_mut(&DecisionKey::from(key))
            .filter(|entry| entry.decision.expires_at_ms > now_ms)?;

        let seen = match entry
            .spans
            .binary_search_by_key(&mark.span, |other| other.span)
        {
            Ok(place) if entry.spans[place].digest == mark.digest => Seen::Identical,
            Ok(_) => Seen::Conflicting,
            Err(place) => {
                let before = entry.bytes();
                entry.spans.insert(place, mark);
                self.bytes += entry.bytes() - before;
                Seen::New
            }
        };

        Some((entry.decision.clone(), seen))
    }

    pub(super) fn insert(
        &mut self,
        key: &TraceKey,
        decision: Decision,
        spans: impl IntoIterator<Item = SpanMark>,
    ) {
        let key = DecisionKey::from(key);
        let mut spans: Vec<SpanMark> = spans.into_iter().collect();
        spans.sort_unstable_by_key(|mark| mark.span);
        spans.shrink_to_fit();

        self.order.push_back((decision.expires_at_ms, key));
        let entry = Entry { decision, spans };
        self.bytes += entry.bytes();

        if let Some(replaced) = self.entries.insert(key, entry) {
            self.bytes -= replaced.bytes();
        }
    }

    /// Forgets the decisions that expired by `now_ms`, then the oldest ones until the cache takes
    /// at most `max_bytes`. Returns how many went before their time.
    pub(super) fn trim(&mut self, now_ms: u64, max_bytes: usize) -> u64 {
        let mut early = 0;

        while let Some(&(expires_at_ms, key)) = self.order.front() {
            let expired = expires_at_ms <= now_ms;

            if !expired && self.bytes <= max_bytes {
                break;
            }

            self.order.pop_front();

            let current = self
                .entries
                .get(&key)
                .is_some_and(|entry| entry.decision.expires_at_ms == expires_at_ms);

            if current && let Some(entry) = self.entries.remove(&key) {
                self.bytes -= entry.bytes();
                early += u64::from(!expired);
            }
        }

        // Hand memory back once a burst has drained.
        if self.entries.capacity() > 4 * self.entries.len().max(1_024) {
            self.entries.shrink_to_fit();
            self.order.shrink_to_fit();
        }

        early
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(trace: u64) -> TraceKey {
        TraceKey {
            org_id: "org".into(),
            trace_id: format!("{trace:032x}"),
        }
    }

    fn decision(expires_at_ms: u64) -> Decision {
        Decision {
            kept: true,
            stream: Some("default".into()),
            reason: SamplingReason::Error,
            policy_version: 1,
            expires_at_ms,
        }
    }

    fn mark(span: u64, digest: u8) -> SpanMark {
        SpanMark::new(&format!("{span:016x}"), &[digest; 32])
    }

    #[test]
    fn a_span_is_told_identical_conflicting_or_new() {
        let mut cache = DecisionCache::default();
        cache.insert(&key(1), decision(100), [mark(9, 1), mark(3, 1)]);

        let seen = |cache: &mut DecisionCache, mark| cache.follow(&key(1), mark, 0).unwrap().1;

        assert_eq!(seen(&mut cache, mark(3, 1)), Seen::Identical);
        assert_eq!(seen(&mut cache, mark(9, 2)), Seen::Conflicting);
        assert_eq!(seen(&mut cache, mark(5, 1)), Seen::New);
        assert_eq!(seen(&mut cache, mark(5, 1)), Seen::Identical);
        assert!(cache.follow(&key(2), mark(3, 1), 0).is_none());
    }

    #[test]
    fn an_expired_decision_is_not_followed_and_goes_at_the_next_trim() {
        let mut cache = DecisionCache::default();
        cache.insert(&key(1), decision(100), [mark(1, 1)]);
        cache.insert(&key(2), decision(200), [mark(1, 1)]);

        assert!(cache.follow(&key(1), mark(1, 1), 100).is_none());
        assert_eq!(cache.trim(100, usize::MAX), 0);
        assert_eq!(cache.len(), 1);
        assert!(cache.follow(&key(2), mark(1, 1), 100).is_some());
    }

    #[test]
    fn a_trace_decided_again_outlives_its_first_expiry() {
        let mut cache = DecisionCache::default();
        cache.insert(&key(1), decision(100), [mark(1, 1)]);
        cache.insert(&key(1), decision(300), [mark(2, 1)]);

        cache.trim(200, usize::MAX);

        assert_eq!(cache.len(), 1);
        assert!(cache.follow(&key(1), mark(2, 1), 200).is_some());
    }

    #[test]
    fn the_oldest_decisions_go_first_when_the_cache_is_over_its_size() {
        let mut cache = DecisionCache::default();

        for trace in 0..1_000 {
            cache.insert(
                &key(trace),
                decision(10_000 + trace),
                [mark(1, 1), mark(2, 1)],
            );
        }

        let limit = cache.bytes() / 4;
        let early = cache.trim(0, limit);

        assert!(cache.bytes() <= limit);
        assert_eq!(early, 1_000 - cache.len() as u64);
        assert!(cache.follow(&key(0), mark(1, 1), 0).is_none());
        assert!(cache.follow(&key(999), mark(1, 1), 0).is_some());
    }

    #[test]
    fn an_empty_cache_accounts_for_nothing() {
        let mut cache = DecisionCache::default();
        cache.insert(&key(1), decision(100), [mark(1, 1)]);
        cache.follow(&key(1), mark(2, 1), 0);
        cache.insert(&key(1), decision(150), [mark(1, 1)]);
        cache.trim(1_000, usize::MAX);

        assert_eq!(cache.len(), 0);
        assert_eq!(cache.bytes(), 0);
    }
}
