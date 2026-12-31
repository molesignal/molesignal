// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// 服务自身遥测配置。
///
/// `enabled` is the master switch. Metrics and Profiles can be disabled independently through
/// `metrics_enabled` and `profiles_enabled`; Trace capture also follows `telemetry.trace`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelfCollectSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub metrics_enabled: bool,
    #[serde(default = "default_metrics_interval", with = "crate::config::duration")]
    pub metrics_interval: Duration,
    #[serde(default = "default_queue_capacity")]
    pub queue_capacity: usize,
    #[serde(default = "default_batch_max_events")]
    pub batch_max_events: usize,
    #[serde(default = "default_batch_max_delay", with = "crate::config::duration")]
    pub batch_max_delay: Duration,
    #[serde(default = "default_flush_timeout", with = "crate::config::duration")]
    pub flush_timeout: Duration,
    #[serde(default)]
    pub profiles_enabled: bool,
    #[serde(default = "default_profile_kinds")]
    pub profile_kinds: Vec<String>,
    #[serde(default = "default_profile_interval", with = "crate::config::duration")]
    pub profile_interval: Duration,
    #[serde(default = "default_profile_duration", with = "crate::config::duration")]
    pub profile_duration: Duration,
}

impl Default for SelfCollectSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            metrics_enabled: true,
            metrics_interval: default_metrics_interval(),
            queue_capacity: default_queue_capacity(),
            batch_max_events: default_batch_max_events(),
            batch_max_delay: default_batch_max_delay(),
            flush_timeout: default_flush_timeout(),
            profiles_enabled: false,
            profile_kinds: default_profile_kinds(),
            profile_interval: default_profile_interval(),
            profile_duration: default_profile_duration(),
        }
    }
}

impl SelfCollectSettings {
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.enabled && self.metrics_enabled && self.metrics_interval.is_zero() {
            anyhow::bail!("telemetry.self_collect.metrics_interval must be greater than zero");
        }

        if self.queue_capacity == 0 {
            anyhow::bail!("telemetry.self_collect.queue_capacity must be greater than zero");
        }

        if self.batch_max_events == 0 {
            anyhow::bail!("telemetry.self_collect.batch_max_events must be greater than zero");
        }

        if self.batch_max_delay.is_zero() {
            anyhow::bail!("telemetry.self_collect.batch_max_delay must be greater than zero");
        }

        if self.flush_timeout.is_zero() {
            anyhow::bail!("telemetry.self_collect.flush_timeout must be greater than zero");
        }

        if self.enabled && self.profiles_enabled {
            self.validate_profiles()?;
        }

        Ok(())
    }

    fn validate_profiles(&self) -> anyhow::Result<()> {
        if self.profile_interval.is_zero() {
            anyhow::bail!("telemetry.self_collect.profile_interval must be greater than zero");
        }

        if !(Duration::from_secs(1)..=Duration::from_secs(120)).contains(&self.profile_duration) {
            anyhow::bail!("telemetry.self_collect.profile_duration must be between 1s and 120s");
        }

        if self.profile_kinds.is_empty() {
            anyhow::bail!("telemetry.self_collect.profile_kinds must not be empty");
        }

        for kind in &self.profile_kinds {
            if !matches!(kind.as_str(), "cpu" | "heap") {
                anyhow::bail!(
                    "telemetry.self_collect.profile_kinds contains unsupported kind `{kind}`"
                );
            }
        }

        Ok(())
    }
}

const fn default_true() -> bool {
    true
}

const fn default_metrics_interval() -> Duration {
    Duration::from_secs(15)
}

const fn default_queue_capacity() -> usize {
    8192
}

const fn default_batch_max_events() -> usize {
    256
}

const fn default_batch_max_delay() -> Duration {
    Duration::from_secs(1)
}

const fn default_flush_timeout() -> Duration {
    Duration::from_secs(5)
}

fn default_profile_kinds() -> Vec<String> {
    vec!["cpu".into()]
}

const fn default_profile_interval() -> Duration {
    Duration::from_secs(600)
}

const fn default_profile_duration() -> Duration {
    Duration::from_secs(10)
}
