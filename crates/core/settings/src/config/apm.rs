// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! `[apm]` bounded projection, storage and query settings.

use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApmSettings {
    #[serde(default = "default_queue_capacity")]
    pub queue_capacity: usize,
    #[serde(default = "default_flush_interval", with = "crate::config::duration")]
    pub flush_interval: Duration,
    #[serde(default = "default_flush_max_snapshots")]
    pub flush_max_snapshots: usize,
    #[serde(default = "default_shutdown_drain", with = "crate::config::duration")]
    pub shutdown_drain: Duration,
    #[serde(default = "default_late_grace", with = "crate::config::duration")]
    pub late_grace: Duration,
    #[serde(default = "default_hot_retention", with = "crate::config::duration")]
    pub hot_retention: Duration,
    #[serde(default = "default_rollup_retention", with = "crate::config::duration")]
    pub rollup_retention: Duration,
    #[serde(default = "default_max_query_range", with = "crate::config::duration")]
    pub max_query_range: Duration,
    #[serde(default = "default_max_exemplars_per_bucket")]
    pub max_exemplars_per_bucket: usize,
    #[serde(default = "default_max_error_samples_per_group")]
    pub max_error_samples_per_group: usize,
    #[serde(default)]
    pub histogram: ApmHistogramSettings,
    #[serde(default)]
    pub version_comparison: ApmVersionComparisonSettings,
}

impl Default for ApmSettings {
    fn default() -> Self {
        Self {
            queue_capacity: default_queue_capacity(),
            flush_interval: default_flush_interval(),
            flush_max_snapshots: default_flush_max_snapshots(),
            shutdown_drain: default_shutdown_drain(),
            late_grace: default_late_grace(),
            hot_retention: default_hot_retention(),
            rollup_retention: default_rollup_retention(),
            max_query_range: default_max_query_range(),
            max_exemplars_per_bucket: default_max_exemplars_per_bucket(),
            max_error_samples_per_group: default_max_error_samples_per_group(),
            histogram: ApmHistogramSettings::default(),
            version_comparison: ApmVersionComparisonSettings::default(),
        }
    }
}

impl ApmSettings {
    pub fn validate(&self) -> anyhow::Result<()> {
        if !(1_024..=1_048_576).contains(&self.queue_capacity) {
            anyhow::bail!("apm.queue_capacity must be between 1024 and 1048576");
        }

        const HOUR: Duration = Duration::from_secs(3_600);
        const DAY: Duration = Duration::from_secs(86_400);

        if !(Duration::from_millis(100)..=Duration::from_secs(60)).contains(&self.flush_interval) {
            anyhow::bail!("apm.flush_interval must be between 100ms and 60s");
        }

        if self.flush_max_snapshots == 0
            || self.flush_max_snapshots > 100_000
            || self.shutdown_drain.is_zero()
            || self.shutdown_drain > Duration::from_secs(300)
        {
            anyhow::bail!(
                "apm flush_max_snapshots and shutdown_drain must be within bounded limits"
            );
        }

        if self.late_grace.is_zero() || self.late_grace >= self.hot_retention {
            anyhow::bail!("apm.late_grace must be non-zero and shorter than hot_retention");
        }

        if !(HOUR..=168 * HOUR).contains(&self.hot_retention)
            || !(DAY..=3_650 * DAY).contains(&self.rollup_retention)
            || self.max_query_range.is_zero()
            || self.max_query_range > self.rollup_retention
        {
            anyhow::bail!("apm retention and max_query_range are inconsistent");
        }

        if !(1..=16).contains(&self.max_exemplars_per_bucket)
            || !(1..=64).contains(&self.max_error_samples_per_group)
        {
            anyhow::bail!("apm exemplar and error sample limits are out of bounds");
        }

        self.histogram.validate()?;
        self.version_comparison.validate()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApmHistogramSettings {
    /// Version of the bucket layout; raised whenever `buckets_per_octave`
    /// changes. Version 1 is the fixed power-of-two buckets of old rows.
    #[serde(default = "default_histogram_schema_version")]
    pub schema_version: u16,
    /// Buckets to each doubling of latency, from 125 µs to about 131 s; the
    /// projector appends +Inf.
    #[serde(default = "default_histogram_buckets_per_octave")]
    pub buckets_per_octave: u16,
}

impl Default for ApmHistogramSettings {
    fn default() -> Self {
        Self {
            schema_version: default_histogram_schema_version(),
            buckets_per_octave: default_histogram_buckets_per_octave(),
        }
    }
}

impl ApmHistogramSettings {
    fn validate(&self) -> anyhow::Result<()> {
        if self.schema_version < 2 {
            anyhow::bail!(
                "apm.histogram.schema_version must be at least 2; 1 is the fixed buckets of old rows"
            );
        }

        if !(1..=16).contains(&self.buckets_per_octave) {
            anyhow::bail!("apm.histogram.buckets_per_octave must be between 1 and 16");
        }

        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApmVersionComparisonSettings {
    #[serde(default = "default_min_requests_per_version")]
    pub min_requests_per_version: u64,
}

impl Default for ApmVersionComparisonSettings {
    fn default() -> Self {
        Self {
            min_requests_per_version: default_min_requests_per_version(),
        }
    }
}

impl ApmVersionComparisonSettings {
    fn validate(&self) -> anyhow::Result<()> {
        if !(1..=10_000_000).contains(&self.min_requests_per_version) {
            anyhow::bail!(
                "apm.version_comparison.min_requests_per_version must be between 1 and 10000000"
            );
        }

        Ok(())
    }
}

fn default_queue_capacity() -> usize {
    65_536
}

fn default_flush_interval() -> Duration {
    Duration::from_secs(5)
}

fn default_flush_max_snapshots() -> usize {
    10_000
}

fn default_shutdown_drain() -> Duration {
    Duration::from_secs(10)
}

fn default_late_grace() -> Duration {
    Duration::from_secs(300)
}

fn default_hot_retention() -> Duration {
    Duration::from_secs(24 * 3600)
}

fn default_rollup_retention() -> Duration {
    Duration::from_secs(30 * 86_400)
}

fn default_max_query_range() -> Duration {
    Duration::from_secs(30 * 86_400)
}

fn default_max_exemplars_per_bucket() -> usize {
    3
}

fn default_max_error_samples_per_group() -> usize {
    8
}

fn default_histogram_schema_version() -> u16 {
    2
}

fn default_histogram_buckets_per_octave() -> u16 {
    8
}

fn default_min_requests_per_version() -> u64 {
    1_000
}
