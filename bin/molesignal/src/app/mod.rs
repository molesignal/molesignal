// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! MoleSignal 应用层。
//!
//! 每个子模块对应一个 domain 上下文，负责编排该上下文的 use case：
//! 接收命令 → 调用 domain 服务和 repository trait → 返回结果。
//!
//! app 层只依赖 domain 抽象，不直接依赖 infra 实现。
//! 具体绑定在 server crate 的启动阶段完成。

pub mod agent_usage;
pub mod alerting;
pub mod apm;
pub mod attribute_diff;
pub mod audit_read;
pub mod audit_stream;
pub mod automations;
pub mod business_impact;
pub mod changes;
pub mod cluster;
pub mod dashboard;
pub mod egress;
pub mod entities;
pub mod iam;
pub mod intake;
pub mod issues;
pub mod log_inspection;
pub mod log_patterns;
pub mod mcp;
pub mod node_agent;
pub mod notify;
pub mod onboarding;
pub mod profile_storage;
pub mod profiling;
pub mod query;
pub mod recommendations;
pub mod reporting;
pub mod rum;
pub mod scoring;
pub mod search;
pub mod self_telemetry;
pub mod skills;
pub mod status_page;
pub mod synthetics;
pub mod tools;
pub mod trace;
pub mod web;
