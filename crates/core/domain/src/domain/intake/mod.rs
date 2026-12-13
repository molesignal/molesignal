// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! 采集上下文：原始事件、批次、写入结果。

pub mod usage;

use async_trait::async_trait;
use kernel::{Result, ids::Id, time::TimestampMicros};
use serde::{Deserialize, Serialize};

use crate::domain::{storage::DatasetTypeId, stream::StreamType};

/// Stable intake identity used as the final keyset-pagination tie-breaker
/// for log-backed datasets. The trusted application layer overwrites any
/// client-provided value under this reserved field name.
pub const EVENT_ID_FIELD: &str = "_event_id";

/// 单条原始事件。日志/指标/trace 用相同的载体（区别在 `stream_type` 与字段约束）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawEvent {
    pub timestamp: TimestampMicros,
    pub fields: serde_json::Map<String, serde_json::Value>,
}

/// 一次写入提交的批次。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntakeBatch {
    pub batch_id: Id,
    pub org_id: Id,
    pub stream: String,
    pub stream_type: StreamType,
    pub events: Vec<RawEvent>,
    pub received_at: TimestampMicros,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntakeResult {
    pub accepted: usize,
    pub rejected: usize,
    pub errors: Vec<IntakeError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IntakeError {
    pub index: usize,
    pub reason: String,
}

/// 写入端口（端口-适配器中的"端口"）。
/// infra 层基于 WAL/buffer/parquet 实现。
#[async_trait]
pub trait IntakeSink: Send + Sync {
    async fn write(&self, batch: IntakeBatch) -> Result<IntakeResult>;

    fn primary_dataset_type(&self, stream_type: StreamType) -> Result<DatasetTypeId> {
        crate::domain::storage::primary_dataset_type(stream_type)
    }

    /// 生产 WAL/buffer sink 显式声明支持独立派生数据集。内存与测试 sink 默认关闭，
    /// 避免自动投影改变只验证原始批次的测试语义。
    fn supports_derived_datasets(&self) -> bool {
        false
    }

    /// Metering is supplied by the trusted application boundary, never by clients.
    async fn write_metered_dataset(
        &self,
        dataset_type: DatasetTypeId,
        batch: IntakeBatch,
        _collected_bytes: Option<u64>,
    ) -> Result<IntakeResult> {
        self.write_dataset(dataset_type, batch).await
    }

    /// Write a physical dataset without metering (legacy or derived data).
    async fn write_dataset(
        &self,
        dataset_type: DatasetTypeId,
        batch: IntakeBatch,
    ) -> Result<IntakeResult> {
        if dataset_type != self.primary_dataset_type(batch.stream_type)? {
            return Err(kernel::Error::invalid(format!(
                "intake sink does not support physical dataset `{dataset_type}`"
            )));
        }

        self.write(batch).await
    }
}

/// A span row's fields by name, as the row path's [`RawEvent`] holds them and as the columnar
/// trace path reads them from the span itself.
pub trait SpanFields {
    fn timestamp(&self) -> TimestampMicros;
    /// The field's value when it is a string.
    fn text(&self, name: &str) -> Option<&str>;
    /// The field's value when it is an integer: an i64, or a u64 above `i64::MAX` wrapped.
    fn integer(&self, name: &str) -> Option<i64>;
    /// The field's value when it is a non-negative integer.
    fn unsigned(&self, name: &str) -> Option<u64>;
}

impl SpanFields for RawEvent {
    fn timestamp(&self) -> TimestampMicros {
        self.timestamp
    }

    fn text(&self, name: &str) -> Option<&str> {
        self.fields.get(name).and_then(serde_json::Value::as_str)
    }

    fn integer(&self, name: &str) -> Option<i64> {
        let value = self.fields.get(name)?;
        value
            .as_i64()
            .or_else(|| value.as_u64().map(|value| value as i64))
    }

    fn unsigned(&self, name: &str) -> Option<u64> {
        self.fields.get(name).and_then(serde_json::Value::as_u64)
    }
}

impl<T: SpanFields + ?Sized> SpanFields for &T {
    fn timestamp(&self) -> TimestampMicros {
        (**self).timestamp()
    }

    fn text(&self, name: &str) -> Option<&str> {
        (**self).text(name)
    }

    fn integer(&self, name: &str) -> Option<i64> {
        (**self).integer(name)
    }

    fn unsigned(&self, name: &str) -> Option<u64> {
        (**self).unsigned(name)
    }
}

/// trace 观测端口：写入路径对 trace 批次旁路观察 span，派生服务间调用边。
///
/// 由 infra 实现（span 配对 + 分钟桶聚合），写入用例在 `stream_type == Traces`
/// 时旁路调用；为 None 时零开销。同步、不阻塞写入（纯内存累计）。
pub trait ServiceGraphObserver: Send + Sync {
    /// Observes a batch of spans by the fields of their rows (`trace_id`, `span_id`,
    /// `parent_span_id`, `service.name`, `duration_ns`, `status_code`, ...).
    fn observe_spans(&self, org_id: &Id, spans: &[&dyn SpanFields]);

    /// Observes a batch of trace span events.
    fn observe(&self, org_id: &Id, events: &[RawEvent]) {
        let spans: Vec<&dyn SpanFields> = events
            .iter()
            .map(|event| event as &dyn SpanFields)
            .collect();

        self.observe_spans(org_id, &spans);
    }
}

/// 写入前的领域服务：schema 推断、字段标准化、丢弃策略。
pub mod services {
    use super::*;

    /// 从批次中推断字段类型，用于 schema 演化。
    pub fn infer_schema_delta(
        _batch: &IntakeBatch,
    ) -> Vec<(String, crate::domain::stream::FieldType)> {
        // 真实实现：遍历样本事件，按 json 类型映射到 FieldType
        Vec::new()
    }
}
