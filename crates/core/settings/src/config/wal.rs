// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! `[wal]`: the write-ahead log in object storage.
//!
//! A write is acknowledged once its group's WAL object is in the object store; nothing a node
//! acknowledged lives only on its disk. Each process holds a writer lease in Postgres and stops
//! acknowledging before it can lapse; once it has lapsed, another node takes the writer's
//! unflushed objects over.

use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WalSettings {
    /// The writer lease. A node that stops renewing it is taken over this long after its last
    /// renewal (plus up to one `takeover_interval`). Minimum 3s.
    #[serde(default = "default_lease", with = "super::duration")]
    pub lease: Duration,
    /// The most one WAL object holds, in MiB. Writes that arrive while the previous object of
    /// their lane is being written are grouped into the next one, up to this size, whichever
    /// datasets they belong to.
    #[serde(default = "default_max_group_size")]
    pub max_group_size: u32,
    /// The WAL objects a node writes at once. Each dataset's writes go to one lane while any of
    /// them waits, and the writes of every dataset in a lane share its objects. 0 counts as 1.
    #[serde(default = "default_concurrent_objects")]
    pub concurrent_objects: u32,
    /// How long one object write may take.
    #[serde(default = "default_put_timeout", with = "super::duration")]
    pub put_timeout: Duration,
    /// Attempts per object write before the writes in it are refused.
    #[serde(default = "default_put_attempts")]
    pub put_attempts: u32,
    /// How often a node looks for lapsed writers to take over.
    #[serde(default = "default_takeover_interval", with = "super::duration")]
    pub takeover_interval: Duration,
    /// Seal WAL objects with the cipher root key (KEK).
    #[serde(default)]
    pub encrypt: bool,
    /// The most a takeover holds in memory before it publishes a segment, in MiB. 0 counts as 1.
    #[serde(default = "default_max_takeover_size")]
    pub max_takeover_size: u32,
}

impl WalSettings {
    pub fn lease(&self) -> Duration {
        self.lease.max(Duration::from_secs(3))
    }

    pub fn max_group_bytes(&self) -> usize {
        (self.max_group_size.max(1) as usize).saturating_mul(1024 * 1024)
    }

    pub fn concurrent_objects(&self) -> usize {
        self.concurrent_objects.max(1) as usize
    }

    pub fn put_timeout(&self) -> Duration {
        self.put_timeout.max(Duration::from_secs(1))
    }

    pub fn takeover_interval(&self) -> Duration {
        self.takeover_interval.max(Duration::from_secs(1))
    }

    pub fn max_takeover_bytes(&self) -> usize {
        (self.max_takeover_size.max(1) as usize).saturating_mul(1024 * 1024)
    }
}

fn default_lease() -> Duration {
    Duration::from_secs(15)
}

fn default_max_group_size() -> u32 {
    8
}

fn default_concurrent_objects() -> u32 {
    4
}

fn default_put_timeout() -> Duration {
    Duration::from_secs(10)
}

fn default_put_attempts() -> u32 {
    3
}

fn default_takeover_interval() -> Duration {
    Duration::from_secs(5)
}

fn default_max_takeover_size() -> u32 {
    512
}

impl Default for WalSettings {
    fn default() -> Self {
        Self {
            lease: default_lease(),
            max_group_size: default_max_group_size(),
            concurrent_objects: default_concurrent_objects(),
            put_timeout: default_put_timeout(),
            put_attempts: default_put_attempts(),
            takeover_interval: default_takeover_interval(),
            encrypt: false,
            max_takeover_size: default_max_takeover_size(),
        }
    }
}
