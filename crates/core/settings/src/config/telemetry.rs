// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! `[telemetry]` / `[profiling]` —— 进程日志、OTLP、自遥测回灌与 pprof listener。

use std::{collections::BTreeMap, time::Duration};

use serde::{Deserialize, Serialize};

mod self_collect;

pub use self_collect::SelfCollectSettings;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelemetrySettings {
    #[serde(default = "default_log_level")]
    pub log_level: String,
    #[serde(default = "default_log_format")]
    pub log_format: String,
    #[serde(default = "default_log_output")]
    pub log_output: String,
    #[serde(default)]
    pub log_directory: Option<String>,
    #[serde(default)]
    pub log_rotation: Option<String>,
    #[serde(default)]
    pub log_max_files: Option<usize>,
    #[serde(default)]
    pub self_collect: SelfCollectSettings,
    #[serde(default)]
    pub trace: TraceSettings,
}

fn default_log_level() -> String {
    "info".into()
}

fn default_log_format() -> String {
    "text".into()
}

fn default_log_output() -> String {
    "console".into()
}

impl Default for TelemetrySettings {
    fn default() -> Self {
        Self {
            log_level: default_log_level(),
            log_format: default_log_format(),
            log_output: default_log_output(),
            log_directory: None,
            log_rotation: None,
            log_max_files: None,
            self_collect: SelfCollectSettings::default(),
            trace: TraceSettings::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceSettings {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 部署级最高优先级开关，运行时策略不可覆盖。
    #[serde(default)]
    pub force_disabled: bool,
    #[serde(default = "default_trace_filter")]
    pub filter: String,
    #[serde(default = "default_deployment_environment")]
    pub deployment_environment: String,
    #[serde(default = "default_normal_sample_ratio")]
    pub normal_sample_ratio: f64,
    #[serde(default = "default_development_sample_ratio")]
    pub development_sample_ratio: f64,
    #[serde(default = "default_decision_window", with = "crate::config::duration")]
    pub decision_window: Duration,
    #[serde(default = "default_root_grace", with = "crate::config::duration")]
    pub root_grace: Duration,
    #[serde(default = "default_decision_cache", with = "crate::config::duration")]
    pub decision_cache: Duration,
    #[serde(default = "default_tail_max_traces")]
    pub tail_max_traces: usize,
    /// 未决链路的内存上限，单位 MiB。
    #[serde(default = "default_tail_memory_size")]
    pub tail_memory_size: usize,
    #[serde(default = "default_trace_max_spans")]
    pub max_spans_per_trace: usize,
    #[serde(default = "default_trace_max_attributes")]
    pub max_attributes_per_span: usize,
    #[serde(default = "default_trace_max_events")]
    pub max_events_per_span: usize,
    #[serde(default = "default_trace_max_links")]
    pub max_links_per_span: usize,
    /// 单个字符串属性的最大长度，单位 UTF-8 字节。
    #[serde(default = "default_trace_max_string_length")]
    pub max_string_length: usize,
    #[serde(
        default = "default_trace_shutdown_timeout",
        with = "crate::config::duration"
    )]
    pub shutdown_timeout: Duration,
    #[serde(default)]
    pub slow_thresholds: TraceSlowThresholds,
    #[serde(default)]
    pub external: ExternalTraceExporterSettings,
}

impl Default for TraceSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            force_disabled: false,
            filter: default_trace_filter(),
            deployment_environment: default_deployment_environment(),
            normal_sample_ratio: default_normal_sample_ratio(),
            development_sample_ratio: default_development_sample_ratio(),
            decision_window: default_decision_window(),
            root_grace: default_root_grace(),
            decision_cache: default_decision_cache(),
            tail_max_traces: default_tail_max_traces(),
            tail_memory_size: default_tail_memory_size(),
            max_spans_per_trace: default_trace_max_spans(),
            max_attributes_per_span: default_trace_max_attributes(),
            max_events_per_span: default_trace_max_events(),
            max_links_per_span: default_trace_max_links(),
            max_string_length: default_trace_max_string_length(),
            shutdown_timeout: default_trace_shutdown_timeout(),
            slow_thresholds: TraceSlowThresholds::default(),
            external: ExternalTraceExporterSettings::default(),
        }
    }
}

impl TraceSettings {
    pub fn effective_enabled(&self) -> bool {
        self.enabled && !self.force_disabled
    }

    pub fn effective_normal_sample_ratio(&self) -> f64 {
        if matches!(
            self.deployment_environment.to_ascii_lowercase().as_str(),
            "development" | "dev" | "test"
        ) {
            self.development_sample_ratio
        } else {
            self.normal_sample_ratio
        }
    }

    pub fn runtime_policy(&self) -> signals::tail_sampling::TraceRuntimePolicy {
        use signals::tail_sampling::{SlowThresholds, TraceRuntimePolicy};

        TraceRuntimePolicy {
            version: 1,
            enabled: self.effective_enabled(),
            normal_sample_ratio: self.effective_normal_sample_ratio(),
            decision_window_ms: millis(self.decision_window),
            root_grace_ms: millis(self.root_grace),
            decision_cache_ms: millis(self.decision_cache),
            max_traces: self.tail_max_traces,
            memory_bytes: self.tail_memory_size.saturating_mul(1024 * 1024),
            max_spans_per_trace: self.max_spans_per_trace,
            slow_thresholds_ms: SlowThresholds {
                http: millis(self.slow_thresholds.http),
                query: millis(self.slow_thresholds.query),
                batch_intake: millis(self.slow_thresholds.batch_intake),
                database: millis(self.slow_thresholds.database),
                object_store: millis(self.slow_thresholds.object_store),
                external: millis(self.slow_thresholds.external),
                background: millis(self.slow_thresholds.background),
                other: millis(self.slow_thresholds.http),
            },
            route_slow_thresholds_ms: BTreeMap::new(),
            rules: Vec::new(),
        }
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if self.filter.trim().is_empty() {
            anyhow::bail!("telemetry.trace.filter must not be empty");
        }

        tracing_subscriber::EnvFilter::try_new(&self.filter)
            .map_err(|error| anyhow::anyhow!("invalid telemetry.trace.filter: {error}"))?;

        for (field, value) in [
            ("normal_sample_ratio", self.normal_sample_ratio),
            ("development_sample_ratio", self.development_sample_ratio),
        ] {
            if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                anyhow::bail!("telemetry.trace.{field} must be between 0 and 1");
            }
        }

        if !(Duration::from_secs(5)..=Duration::from_secs(120)).contains(&self.decision_window) {
            anyhow::bail!("telemetry.trace.decision_window must be between 5s and 120s");
        }

        if self.root_grace.is_zero()
            || self.decision_cache < self.decision_window
            || self.tail_max_traces == 0
            || self.tail_memory_size == 0
            || self.max_spans_per_trace == 0
            || self.max_attributes_per_span == 0
            || self.max_events_per_span == 0
            || self.max_links_per_span == 0
            || self.max_string_length == 0
            || self.shutdown_timeout.is_zero()
        {
            anyhow::bail!("telemetry.trace limits and timeouts must be greater than zero");
        }

        self.slow_thresholds.validate()?;
        self.external.validate()
    }
}

fn millis(value: Duration) -> u64 {
    u64::try_from(value.as_millis()).unwrap_or(u64::MAX)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceSlowThresholds {
    #[serde(default = "default_http_slow", with = "crate::config::duration")]
    pub http: Duration,
    #[serde(default = "default_query_slow", with = "crate::config::duration")]
    pub query: Duration,
    #[serde(default = "default_intake_slow", with = "crate::config::duration")]
    pub batch_intake: Duration,
    #[serde(default = "default_database_slow", with = "crate::config::duration")]
    pub database: Duration,
    #[serde(
        default = "default_object_store_slow",
        with = "crate::config::duration"
    )]
    pub object_store: Duration,
    #[serde(default = "default_external_slow", with = "crate::config::duration")]
    pub external: Duration,
    #[serde(default = "default_background_slow", with = "crate::config::duration")]
    pub background: Duration,
}

impl Default for TraceSlowThresholds {
    fn default() -> Self {
        Self {
            http: default_http_slow(),
            query: default_query_slow(),
            batch_intake: default_intake_slow(),
            database: default_database_slow(),
            object_store: default_object_store_slow(),
            external: default_external_slow(),
            background: default_background_slow(),
        }
    }
}

impl TraceSlowThresholds {
    fn validate(&self) -> anyhow::Result<()> {
        if [
            self.http,
            self.query,
            self.batch_intake,
            self.database,
            self.object_store,
            self.external,
            self.background,
        ]
        .contains(&Duration::ZERO)
        {
            anyhow::bail!("telemetry.trace.slow_thresholds values must be greater than zero");
        }

        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalTraceExporterSettings {
    #[serde(default)]
    pub endpoint: String,
    #[serde(default = "default_otlp_protocol")]
    pub protocol: String,
    #[serde(default = "default_export_timeout", with = "crate::config::duration")]
    pub timeout: Duration,
    #[serde(default = "default_export_queue_capacity")]
    pub queue_capacity: usize,
    #[serde(default = "default_export_batch_size")]
    pub batch_size: usize,
    #[serde(default)]
    pub gzip: bool,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub custom_ca_file: Option<String>,
    #[serde(default)]
    pub client_certificate_file: Option<String>,
    #[serde(default)]
    pub client_key_file: Option<String>,
    #[serde(default)]
    pub allow_self_export: bool,
}

impl Default for ExternalTraceExporterSettings {
    fn default() -> Self {
        Self {
            endpoint: String::new(),
            protocol: default_otlp_protocol(),
            timeout: default_export_timeout(),
            queue_capacity: default_export_queue_capacity(),
            batch_size: default_export_batch_size(),
            gzip: false,
            headers: BTreeMap::new(),
            custom_ca_file: None,
            client_certificate_file: None,
            client_key_file: None,
            allow_self_export: false,
        }
    }
}

impl ExternalTraceExporterSettings {
    fn validate(&self) -> anyhow::Result<()> {
        if !matches!(self.protocol.as_str(), "grpc" | "http/protobuf") {
            anyhow::bail!("telemetry.trace.external.protocol must be `grpc` or `http/protobuf`");
        }

        if self.endpoint.is_empty() {
            return Ok(());
        }

        let url = url::Url::parse(&self.endpoint)
            .map_err(|error| anyhow::anyhow!("invalid Trace OTLP endpoint: {error}"))?;

        if !matches!(url.scheme(), "http" | "https") {
            anyhow::bail!("Trace OTLP endpoint must use http or https");
        }

        if self.timeout.is_zero() || self.queue_capacity == 0 || self.batch_size == 0 {
            anyhow::bail!("Trace exporter timeout, queue, and batch values must be non-zero");
        }

        if self.client_certificate_file.is_some() != self.client_key_file.is_some() {
            anyhow::bail!("Trace exporter mTLS certificate and key must be configured together");
        }

        for (name, value) in &self.headers {
            if name.trim().is_empty() || value.trim().is_empty() {
                anyhow::bail!("Trace exporter headers must not contain empty names/values");
            }

            let sensitive = matches!(
                name.to_ascii_lowercase().as_str(),
                "authorization" | "proxy-authorization" | "x-api-key"
            );

            if sensitive && !(value.starts_with("env:") || value.starts_with("secret:")) {
                anyhow::bail!("sensitive Trace exporter header `{name}` must use env: or secret:");
            }
        }

        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfilingSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_profiling_bind")]
    pub bind: String,
    #[serde(default = "default_profiling_port")]
    pub port: u16,
    #[serde(default)]
    pub allow_remote: bool,
}

impl Default for ProfilingSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: default_profiling_bind(),
            port: default_profiling_port(),
            allow_remote: false,
        }
    }
}

impl ProfilingSettings {
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.enabled && self.bind.trim().is_empty() {
            anyhow::bail!("profiling.bind must not be empty when profiling is enabled");
        }

        if self.enabled && self.port == 0 {
            anyhow::bail!("profiling.port must be greater than zero when profiling is enabled");
        }

        if self.enabled {
            let bind = self.bind.parse::<std::net::IpAddr>().map_err(|error| {
                anyhow::anyhow!("profiling.bind must be an IP address: {error}")
            })?;

            if !self.allow_remote && !bind.is_loopback() {
                anyhow::bail!("profiling.bind must be loopback unless profiling.allow_remote=true");
            }
        }

        Ok(())
    }
}

fn default_true() -> bool {
    true
}

fn default_trace_filter() -> String {
    "info".into()
}

fn default_deployment_environment() -> String {
    "production".into()
}

fn default_normal_sample_ratio() -> f64 {
    0.1
}

fn default_development_sample_ratio() -> f64 {
    1.0
}

fn default_decision_window() -> Duration {
    Duration::from_secs(30)
}

fn default_root_grace() -> Duration {
    Duration::from_secs(1)
}

fn default_decision_cache() -> Duration {
    Duration::from_secs(300)
}

fn default_tail_max_traces() -> usize {
    10_000
}

fn default_tail_memory_size() -> usize {
    256
}

fn default_trace_max_spans() -> usize {
    1_000
}

fn default_trace_max_attributes() -> usize {
    128
}

fn default_trace_max_events() -> usize {
    128
}

fn default_trace_max_links() -> usize {
    128
}

fn default_trace_max_string_length() -> usize {
    4 * 1024
}

fn default_trace_shutdown_timeout() -> Duration {
    Duration::from_secs(10)
}

fn default_http_slow() -> Duration {
    Duration::from_secs(1)
}

fn default_query_slow() -> Duration {
    Duration::from_secs(5)
}

fn default_intake_slow() -> Duration {
    Duration::from_secs(2)
}

fn default_database_slow() -> Duration {
    Duration::from_millis(200)
}

fn default_object_store_slow() -> Duration {
    Duration::from_millis(500)
}

fn default_external_slow() -> Duration {
    Duration::from_secs(1)
}

fn default_background_slow() -> Duration {
    Duration::from_secs(30)
}

fn default_otlp_protocol() -> String {
    "grpc".into()
}

fn default_export_timeout() -> Duration {
    Duration::from_secs(5)
}

fn default_export_queue_capacity() -> usize {
    8_192
}

fn default_export_batch_size() -> usize {
    256
}

fn default_profiling_bind() -> String {
    "127.0.0.1".into()
}

fn default_profiling_port() -> u16 {
    5086
}
