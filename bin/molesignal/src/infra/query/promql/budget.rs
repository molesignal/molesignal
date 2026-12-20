// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! The memory PromQL queries may hold in materialized samples, together, at any one time.
//!
//! Admission bounds how many queries run at once, not how much each one holds: a selector may
//! materialize tens of millions of samples, and a few such queries side by side used to exhaust a
//! node's memory and get the process killed. Every query now takes a [`Lease`] on one
//! process-wide [`SampleBudget`] and charges it as its selectors materialize samples. A query
//! that would exceed the whole budget on its own fails at once; one that finds the budget held
//! by other queries waits briefly, then fails with `ResourceExhausted` (HTTP 429), so the caller
//! can retry instead of the node going down.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use kernel::{Error, Result};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Bytes charged per materialized sample: the `(timestamp, value)` pair, the slack a growing
/// vector keeps, and the metadata of series that carry it.
pub(super) const SAMPLE_BYTES: u64 = 48;

/// Bytes one permit stands for.
const PERMIT_BYTES: u64 = 64 * 1024;

/// How long a query waits for budget that other queries hold.
const WAIT: Duration = Duration::from_secs(30);

/// Share of the node's memory limit the budget takes when none is configured.
const AUTO_SHARE: u64 = 4;

/// The budget when the node's memory limit cannot be read.
const FALLBACK_BYTES: u64 = 1024 * 1024 * 1024;

/// The smallest budget, so that a small node still answers ordinary queries.
const MINIMUM_BYTES: u64 = 256 * 1024 * 1024;

pub struct SampleBudget {
    permits: Arc<Semaphore>,
    total: u32,
    wait: Duration,
}

impl SampleBudget {
    pub fn new(bytes: u64) -> Arc<Self> {
        let total = bytes.div_ceil(PERMIT_BYTES).clamp(1, u64::from(u32::MAX)) as u32;

        Arc::new(Self {
            permits: Arc::new(Semaphore::new(total as usize)),
            total,
            wait: WAIT,
        })
    }

    #[cfg(test)]
    fn with_wait(bytes: u64, wait: Duration) -> Arc<Self> {
        let mut budget = Arc::into_inner(Self::new(bytes)).expect("fresh budget");
        budget.wait = wait;
        Arc::new(budget)
    }

    /// The configured size in MiB, or with 0 a quarter of the node's memory limit.
    pub fn sized(configured_mib: u64) -> Arc<Self> {
        if configured_mib > 0 {
            return Self::new(configured_mib * 1024 * 1024);
        }

        let limit = memory_limit_bytes().map_or(FALLBACK_BYTES, |bytes| bytes / AUTO_SHARE);
        Self::new(limit.max(MINIMUM_BYTES))
    }

    pub fn bytes(&self) -> u64 {
        u64::from(self.total) * PERMIT_BYTES
    }

    pub(super) fn lease(self: &Arc<Self>) -> Arc<Lease> {
        Arc::new(Lease {
            budget: self.clone(),
            held: Mutex::new(Held::default()),
        })
    }
}

/// One query's share of the budget, released when the query ends.
pub(super) struct Lease {
    budget: Arc<SampleBudget>,
    held: Mutex<Held>,
}

#[derive(Default)]
struct Held {
    bytes: u64,
    permits: Option<OwnedSemaphorePermit>,
}

impl Held {
    fn count(&self) -> u32 {
        self.permits
            .as_ref()
            .map_or(0, |permits| permits.num_permits() as u32)
    }
}

impl Lease {
    /// Charges `samples` newly materialized samples.
    pub(super) async fn charge(&self, samples: usize) -> Result<()> {
        if samples == 0 {
            return Ok(());
        }

        let needed = {
            let mut held = self.held.lock().expect("lease lock");
            held.bytes += samples as u64 * SAMPLE_BYTES;

            let wanted = u32::try_from(held.bytes.div_ceil(PERMIT_BYTES)).unwrap_or(u32::MAX);

            if wanted > self.budget.total {
                return Err(Error::resource_exhausted(format!(
                    "promql query needs more than the {} MiB memory budget for samples; \
                     narrow the time window or add label matchers",
                    self.budget.bytes() / (1024 * 1024)
                )));
            }

            wanted.saturating_sub(held.count())
        };

        if needed == 0 {
            return Ok(());
        }

        let permits = match self.budget.permits.clone().try_acquire_many_owned(needed) {
            Ok(permits) => permits,
            Err(_) => tokio::time::timeout(
                self.budget.wait,
                self.budget.permits.clone().acquire_many_owned(needed),
            )
            .await
            .map_err(|_| {
                Error::resource_exhausted(
                    "promql memory budget is held by other queries; retry later",
                )
            })?
            .map_err(|_| Error::internal("promql memory budget closed"))?,
        };

        let mut held = self.held.lock().expect("lease lock");

        match held.permits.as_mut() {
            Some(existing) => existing.merge(permits),
            None => held.permits = Some(permits),
        }

        Ok(())
    }

    /// Gives back `samples` samples the query no longer holds, such as those a fold has folded.
    pub(super) fn release(&self, samples: usize) {
        if samples == 0 {
            return;
        }

        let mut held = self.held.lock().expect("lease lock");
        held.bytes = held.bytes.saturating_sub(samples as u64 * SAMPLE_BYTES);

        let wanted = u32::try_from(held.bytes.div_ceil(PERMIT_BYTES)).unwrap_or(u32::MAX);
        let surplus = held.count().saturating_sub(wanted);

        if let Some(permits) = held.permits.as_mut()
            && surplus > 0
        {
            drop(permits.split(surplus as usize));
        }
    }
}

tokio::task_local! {
    /// The lease of the query evaluated on this task; absent outside [`PromqlEngine::execute`].
    pub(super) static LEASE: Arc<Lease>;
}

/// The lease of the query running on this task, if any.
pub(super) fn current() -> Option<Arc<Lease>> {
    LEASE.try_with(Arc::clone).ok()
}

/// The container's memory limit (cgroup v2, then v1), or else the machine's memory.
fn memory_limit_bytes() -> Option<u64> {
    let read = |path: &str| std::fs::read_to_string(path).ok();

    if let Some(value) = read("/sys/fs/cgroup/memory.max")
        && let Ok(bytes) = value.trim().parse::<u64>()
    {
        return Some(bytes);
    }

    // cgroup v1 reports "no limit" as a number near the largest page-aligned i64.
    if let Some(value) = read("/sys/fs/cgroup/memory/memory.limit_in_bytes")
        && let Ok(bytes) = value.trim().parse::<u64>()
        && bytes < 1 << 60
    {
        return Some(bytes);
    }

    read("/proc/meminfo")?
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))
        .and_then(|rest| {
            rest.trim()
                .trim_end_matches("kB")
                .trim()
                .parse::<u64>()
                .ok()
        })
        .map(|kib| kib * 1024)
}

#[cfg(test)]
mod tests;
