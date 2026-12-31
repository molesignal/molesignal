// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! `[alert]` 与 `[notify]` —— 告警评估/派发节奏与 SMTP 通知通道。

use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlertSettings {
    #[serde(default = "default_eval_interval", with = "crate::config::duration")]
    pub eval_interval: Duration,
    #[serde(
        default = "default_dispatch_interval",
        with = "crate::config::duration"
    )]
    pub dispatch_interval: Duration,
    #[serde(default = "default_eval_timeout", with = "crate::config::duration")]
    pub eval_timeout: Duration,
    #[serde(default = "default_ack_timeout", with = "crate::config::duration")]
    pub default_ack_timeout: Duration,
}

fn default_eval_interval() -> Duration {
    Duration::from_secs(30)
}

fn default_dispatch_interval() -> Duration {
    Duration::from_secs(10)
}

fn default_eval_timeout() -> Duration {
    Duration::from_secs(10)
}

fn default_ack_timeout() -> Duration {
    Duration::from_secs(300)
}

impl Default for AlertSettings {
    fn default() -> Self {
        Self {
            eval_interval: default_eval_interval(),
            dispatch_interval: default_dispatch_interval(),
            eval_timeout: default_eval_timeout(),
            default_ack_timeout: default_ack_timeout(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotifySettings {
    #[serde(default)]
    pub smtp: SmtpSettings,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SmtpTls {
    None,
    #[default]
    Starttls,
    Tls,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SmtpSettings {
    /// SMTP 启用 ⟺ `host` 非空（无独立开关）。
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub from: String,
    #[serde(default)]
    pub tls: SmtpTls,
    #[serde(default = "default_smtp_timeout", with = "crate::config::duration")]
    pub timeout: Duration,
}

fn default_smtp_timeout() -> Duration {
    Duration::from_secs(10)
}
