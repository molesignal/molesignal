// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! gRPC server 装配入口。
//!
//! 当前挂载的 services：
//! - `intake.v1.IntakeService`（5.x） — 已上线
//! - `arrow_flight.FlightService`（9.x） — 已上线（do_get 实装，其余 RPC 返 Unimplemented）
//! - `query.v1.QueryExecutionService` — 其它节点把查询交给本节点的引擎执行
//! - `cluster.v1.NodeService`（11.x） — 已上线（Heartbeat / List）
//!
//! 另有独立端口的对外 Flight SQL server（spec flight-sql）：[`serve_flight_sql`]，
//! 与上述可信网络端口隔离，默认关闭。

mod alert_sources;
pub mod cluster_server;
pub mod event_server;
pub mod flight;
pub mod intake_server;
pub mod node_control;
pub mod otlp_server;
pub mod probe;
pub mod query_server;
mod realtime_federation;
pub mod realtime_server;
pub mod trace;

use std::{net::SocketAddr, sync::Arc};

use postgres::repositories::cluster::nodes::ClusterNodesRepository;
use settings::{
    FlightSqlSettings, GrpcSettings, NodeAgentControlSettings, OtlpGrpcSettings, ProbeGrpcSettings,
};
use tonic::transport::{Certificate, Identity, Server, ServerTlsConfig};

use crate::api::{
    AppState,
    grpc::{
        cluster_server::ClusterGrpc,
        event_server::EventServiceGrpc,
        flight::{FlightGrpc, sql::server::FlightSqlGrpc},
        intake_server::IntakeGrpc,
        query_server::QueryExecutionGrpc,
    },
    http::client_ip::ClientIpResolverHandle,
};

/// Probe Agent 双端口控制面：注册入口使用服务端 TLS；Control 使用同一 CA 的 mTLS。
pub async fn serve_probe_grpc(state: AppState, settings: &ProbeGrpcSettings) -> anyhow::Result<()> {
    let control = state
        .probe_control
        .clone()
        .ok_or_else(|| anyhow::anyhow!("Probe control service is not initialized"))?;

    let tls = control.server_tls();
    let register_addr: SocketAddr =
        format!("{}:{}", settings.bind, settings.register_port).parse()?;
    let control_addr: SocketAddr =
        format!("{}:{}", settings.bind, settings.control_port).parse()?;
    let max_recv = (settings.max_message_size as usize).saturating_mul(1024 * 1024);

    let register_service = probe::ProbeGrpc::new(
        control.clone(),
        state.storage.object_store.clone(),
        probe::ProbeListener::Register,
    )
    .into_server()
    .max_decoding_message_size(max_recv);

    let register_tls = ServerTlsConfig::new().identity(Identity::from_pem(
        tls.certificate_chain_pem.clone(),
        tls.private_key_pem.clone(),
    ));

    let register_server = async move {
        tracing::info!(addr = %register_addr, "Probe registration gRPC server listening");

        Server::builder()
            .tls_config(register_tls)?
            .layer(trace::layer::GrpcTraceLayer)
            .add_service(register_service)
            .serve(register_addr)
            .await
            .map_err(|error| anyhow::anyhow!("Probe registration gRPC serve: {error}"))
    };

    let control_service = probe::ProbeGrpc::new(
        control,
        state.storage.object_store.clone(),
        probe::ProbeListener::Control,
    )
    .into_server()
    .max_decoding_message_size(max_recv);

    let control_tls = ServerTlsConfig::new()
        .identity(Identity::from_pem(
            tls.certificate_chain_pem,
            tls.private_key_pem,
        ))
        .client_ca_root(Certificate::from_pem(tls.ca_certificate_pem));

    let control_server = async move {
        tracing::info!(addr = %control_addr, "Probe control mTLS gRPC server listening");

        Server::builder()
            .tls_config(control_tls)?
            .layer(trace::layer::GrpcTraceLayer)
            .add_service(control_service)
            .serve(control_addr)
            .await
            .map_err(|error| anyhow::anyhow!("Probe control gRPC serve: {error}"))
    };

    tokio::try_join!(register_server, control_server)?;
    Ok(())
}

/// Node Agent managed-mode control endpoint: one TLS port, client certificates optional at the
/// TLS layer and required by `Session` and `RotateCertificate`.
pub async fn serve_node_agent_grpc(
    state: AppState,
    settings: &NodeAgentControlSettings,
) -> anyhow::Result<()> {
    let addr: SocketAddr = format!("{}:{}", settings.bind, settings.port).parse()?;
    let max_message = (settings.max_message_size as usize).saturating_mul(1024 * 1024);
    let tls = node_control::server_tls_config(state.node_agents.authority());

    let service = node_control::NodeControlGrpc::new(state.node_agents.clone())
        .into_server()
        .max_decoding_message_size(max_message)
        .max_encoding_message_size(max_message);

    // Tasks whose lease or deadline passed end even when no one looks at them.
    let sweeper = state.node_agents.clone();

    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tick.tick().await;

            if let Err(error) = sweeper
                .sweep_expired(kernel::time::TimestampMicros::now())
                .await
            {
                tracing::warn!(%error, "Node Agent task expiry sweep failed");
            }
        }
    });

    tracing::info!(addr = %addr, "Node Agent control gRPC server listening");

    Server::builder()
        .tls_config(tls)?
        .layer(trace::layer::GrpcTraceLayer)
        .add_service(service)
        .serve(addr)
        .await
        .map_err(|error| anyhow::anyhow!("Node Agent control gRPC serve: {error}"))
}

/// 起 tonic server。`grpc.bind:port` 来自 settings；与 HTTP server 在 `bootstrap`
/// 中通过 `tokio::try_join!` 同进程并行。
pub async fn serve_grpc(
    state: AppState,
    grpc: &GrpcSettings,
    alive_window_secs: i64,
) -> anyhow::Result<()> {
    let _ = std::marker::PhantomData::<Arc<dyn ClusterNodesRepository>>;
    let addr: SocketAddr = format!("{}:{}", grpc.bind, grpc.port).parse()?;
    let max_recv = (grpc.max_message_size as usize).saturating_mul(1024 * 1024);

    let intake = IntakeGrpc::new(state.intake.clone())
        .with_self_telemetry_token(state.telemetry.self_telemetry_cluster_token.clone())
        .into_server()
        .max_decoding_message_size(max_recv);

    // Flight server 收到 do_get 后用集群默认 store 读分片。
    let flight = FlightGrpc::new(state.storage.read_store.clone())
        .with_files(state.storage.catalog_files.clone())
        .with_catalog_source(state.storage.catalog_query.clone())
        .with_api_tokens(state.iam.api_tokens.clone())
        .with_iam(state.iam.service.clone())
        .with_cancel_registry(state.cluster.federation_cancel.clone())
        .into_server();

    // 其它节点把查询交给本节点执行：用本节点的引擎，对本地数据完整执行。
    let query_execution = QueryExecutionGrpc::new(
        state.cluster.query_engines.sql.clone(),
        state.cluster.query_engines.promql.clone(),
    )
    .with_batches(state.cluster.query_engines.batches.clone(), max_recv)
    .into_server()
    .max_decoding_message_size(max_recv)
    .max_encoding_message_size(max_recv);

    let cluster =
        ClusterGrpc::new(state.cluster.repository.clone(), alive_window_secs).into_server();

    let trace_candidates = trace::candidate_server::TraceCandidateGrpc::new(
        state.telemetry.trace_pipeline.clone(),
        state.telemetry.self_telemetry_cluster_token.clone(),
    )
    .with_candidate_log(state.telemetry.trace_candidates.candidate_log())
    .into_server()
    .max_decoding_message_size(max_recv);

    // 负责汇总实时规则的 alert 节点来拉本节点的窗口计数：内部 origin 标记加集群 bearer。
    let realtime_counts = realtime_server::RealtimeCountsGrpc::new(
        state.alerting.realtime.clone(),
        state.telemetry.self_telemetry_cluster_token.clone(),
    )
    .into_server();

    // 跨集群事件总线接收端：远端推 CloudEvent 进来，handler 自做 per-org token 鉴权
    // （与联邦 Flight `do_get` 同模型——可信网络端口上对联邦/跨集群调用自校验 bearer）。
    let events = EventServiceGrpc::new(state.clone())
        .into_server()
        .max_decoding_message_size(max_recv);

    tracing::info!(addr = %addr, "grpc server listening");

    Server::builder()
        .layer(trace::layer::GrpcTraceLayer)
        .add_service(intake)
        .add_service(flight)
        .add_service(query_execution)
        .add_service(cluster)
        .add_service(trace_candidates)
        .add_service(realtime_counts)
        .add_service(events)
        .serve(addr)
        .await
        .map_err(|e| anyhow::anyhow!("grpc serve: {e}"))
}

/// 起对外**标准 OTLP gRPC** server（traces/logs/metrics/profiles 四 service）。
///
/// 与 [`serve_grpc`]（内部可信网络：`intake.v1` shard 协议 + NodeService）分端口 ——
/// 本端口只挂 OTLP collector service，每个 `export` RPC 强制 Bearer 鉴权 + `StreamWrite`，
/// 可暴露给用户网络，并由包含 HTTP 或 Intake 能力的节点始终启动。
pub async fn serve_otlp_grpc(state: AppState, settings: &OtlpGrpcSettings) -> anyhow::Result<()> {
    use opentelemetry_proto::tonic::collector::{
        logs::v1::logs_service_server::LogsServiceServer,
        metrics::v1::metrics_service_server::MetricsServiceServer,
        profiles::v1development::profiles_service_server::ProfilesServiceServer,
        trace::v1::trace_service_server::TraceServiceServer,
    };

    use crate::api::grpc::otlp_server::OtlpGrpc;

    let addr: SocketAddr = format!("{}:{}", settings.bind, settings.port).parse()?;
    let max_recv = (settings.max_message_size as usize).saturating_mul(1024 * 1024);
    let svc = OtlpGrpc::new(state);

    tracing::info!(addr = %addr, "otlp grpc server listening");

    Server::builder()
        .layer(trace::layer::GrpcTraceLayer)
        .add_service(TraceServiceServer::new(svc.clone()).max_decoding_message_size(max_recv))
        .add_service(LogsServiceServer::new(svc.clone()).max_decoding_message_size(max_recv))
        .add_service(MetricsServiceServer::new(svc.clone()).max_decoding_message_size(max_recv))
        .add_service(ProfilesServiceServer::new(svc).max_decoding_message_size(max_recv))
        .serve(addr)
        .await
        .map_err(|e| anyhow::anyhow!("otlp grpc serve: {e}"))
}

/// 起对外 Flight SQL server（spec flight-sql）。
///
/// 与 [`serve_grpc`]（可信网络：免鉴权 shard 协议 + NodeService）分端口 ——
/// 本端口仅挂 Flight SQL service，每个 RPC 强制 API token 鉴权，可暴露给
/// 用户网络。caller（bootstrap）按 `flight_sql.enabled` 决定是否调用。
pub async fn serve_flight_sql(state: AppState, settings: &FlightSqlSettings) -> anyhow::Result<()> {
    let addr: SocketAddr = format!("{}:{}", settings.bind, settings.port).parse()?;
    let max_recv = (settings.max_message_size as usize).saturating_mul(1024 * 1024);

    // 这个节点可能没有 HTTP API，密码握手的来源要自己认。
    let client_ip = ClientIpResolverHandle::load(&state).await;

    let flight_sql = FlightSqlGrpc::new(
        state.query.clone(),
        state.iam.api_tokens.clone(),
        state.telemetry.streams.clone(),
        state.iam.service.clone(),
        state.iam.access.clone(),
        settings.clone(),
    )
    .with_second_factors(state.iam.mfa_factors.clone())
    .with_signin_policies(state.iam.signin_policies.clone())
    .with_signin_limiter(state.iam.signin_limiter.clone(), client_ip.clone())
    .into_server()
    .max_decoding_message_size(max_recv);

    tracing::info!(addr = %addr, "flight sql server listening");

    let serve = async {
        Server::builder()
            .layer(trace::layer::GrpcTraceLayer)
            .add_service(flight_sql)
            .serve(addr)
            .await
            .map_err(|e| anyhow::anyhow!("flight sql serve: {e}"))
    };

    tokio::try_join!(serve, client_ip.refresh_from_settings(state))?;
    Ok(())
}
