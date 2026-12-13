// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

use domain::intake::usage::event_bytes;
use serde_json::json;

use super::*;
use crate::trace::{
    fixtures,
    normalization::{PartialReason, SamplingReason},
};

/// The row as `into_raw_event` built it before [`SpanRow`]: the reference the row must match.
fn legacy_raw_event(span: CanonicalSpan) -> RawEvent {
    let mut fields = Map::new();
    fields.insert("trace_id".into(), Value::String(span.trace_id));
    fields.insert("span_id".into(), Value::String(span.span_id));

    if let Some(parent_span_id) = span.parent_span_id {
        fields.insert("parent_span_id".into(), Value::String(parent_span_id));
    }

    fields.insert("trace_flags".into(), Value::from(span.trace_flags));
    fields.insert("trace_state".into(), Value::String(span.trace_state));
    fields.insert("name".into(), Value::String(span.name));
    fields.insert("kind".into(), Value::from(span.kind));

    fields.insert(
        "start_time_unix_nano".into(),
        Value::from(span.start_time_unix_nano),
    );

    fields.insert(
        "end_time_unix_nano".into(),
        Value::from(span.end_time_unix_nano),
    );

    fields.insert("duration_ns".into(), Value::from(span.duration_ns));
    fields.insert("status_code".into(), Value::String(span.status_code));

    if let Some(status_message) = span.status_message {
        fields.insert("status_message".into(), Value::String(status_message));
    }

    for (key, value) in &span.resource.attributes {
        fields.insert(key.clone(), value.clone());
    }

    for (key, value) in &span.attributes {
        fields.insert(key.clone(), value.clone());
    }

    fields
        .entry("service.name")
        .or_insert_with(|| Value::String("unknown_service".into()));

    let effective_service = effective_service_name(
        fields.get("service.name").and_then(Value::as_str),
        fields.get("service.namespace").and_then(Value::as_str),
        fields
            .get("molesignal.execution.role")
            .and_then(Value::as_str),
    );

    fields.insert("service.name".into(), Value::String(effective_service));

    fields.insert(
        "resource".into(),
        serde_json::to_value(&span.resource).unwrap_or(Value::Null),
    );

    fields.insert(
        "scope".into(),
        serde_json::to_value(&span.scope).unwrap_or(Value::Null),
    );

    fields.insert(
        "attributes".into(),
        serde_json::to_value(&span.attributes).unwrap_or(Value::Null),
    );

    fields.insert(
        "events".into(),
        serde_json::to_value(&span.events).unwrap_or(Value::Null),
    );

    fields.insert(
        "links".into(),
        serde_json::to_value(&span.links).unwrap_or(Value::Null),
    );

    fields.insert(
        "dropped_attributes_count".into(),
        Value::from(span.dropped_attributes_count),
    );

    fields.insert(
        "dropped_events_count".into(),
        Value::from(span.dropped_events_count),
    );

    fields.insert(
        "dropped_links_count".into(),
        Value::from(span.dropped_links_count),
    );

    fields.insert("schema_version".into(), Value::from(span.schema_version));

    fields.insert(
        "semantic_conventions_version".into(),
        Value::String(span.semantic_conventions_version),
    );

    fields.insert(
        "sampling_reason".into(),
        serde_json::to_value(span.sampling_reason).unwrap_or(Value::Null),
    );

    fields.insert("partial".into(), Value::Bool(span.partial));

    fields.insert(
        "partial_reasons".into(),
        serde_json::to_value(span.partial_reasons).unwrap_or(Value::Null),
    );

    fields.insert("late".into(), Value::Bool(span.late));
    fields.insert("duplicate".into(), Value::Bool(span.duplicate));
    fields.insert("conflict".into(), Value::Bool(span.conflict));

    RawEvent {
        timestamp: TimestampMicros((span.start_time_unix_nano / 1_000) as i64),
        fields,
    }
}

fn pairs(event: &RawEvent) -> Vec<(String, Value)> {
    event
        .fields
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// Spans whose attributes meet the span's own fields, each other and the fields after them.
fn tricky_spans() -> Vec<CanonicalSpan> {
    let mut plain = CanonicalSpan::new(
        "0af7651916cd43dd8448eb211c80319c".into(),
        "b7ad6b7169203331".into(),
        "GET /".into(),
        2,
        1_700_000_000_123_456_789,
        1_700_000_000_223_456_789,
    );

    plain.parent_span_id = Some("00f067aa0ba902b7".into());
    plain.status_message = Some("bad \"gateway\"\n中文".into());
    plain.sampling_reason = SamplingReason::TrustedForced;
    plain.mark_partial(PartialReason::AttributeLimit);
    plain
        .resource
        .attributes
        .insert("service.name".into(), json!("api"));
    plain
        .resource
        .attributes
        .insert("host.name".into(), json!("h1"));
    plain
        .attributes
        .insert("http.status_code".into(), json!(503));
    plain.attributes.insert("ratio".into(), json!(0.25));
    plain.attributes.insert("big".into(), json!(u64::MAX));
    plain.attributes.insert("negative".into(), json!(-7));
    plain
        .attributes
        .insert("nested".into(), json!({"a": [1, null, "x"]}));
    plain.attributes.insert("nothing".into(), Value::Null);

    // Attributes named like the span's own fields, like the fields after them, and in both sets.
    let mut clashing = plain.clone();
    clashing.parent_span_id = None;
    clashing.status_message = None;
    clashing
        .resource
        .attributes
        .insert("name".into(), json!("resource name"));
    clashing
        .resource
        .attributes
        .insert("parent_span_id".into(), json!("from resource"));
    clashing
        .resource
        .attributes
        .insert("late".into(), json!("resource late"));
    clashing
        .attributes
        .insert("host.name".into(), json!("span host"));
    clashing.attributes.insert("trace_id".into(), json!(42));
    clashing
        .attributes
        .insert("resource".into(), json!("shadow"));
    clashing.attributes.insert("conflict".into(), json!([1]));
    clashing.attributes.insert("service.name".into(), json!(7));

    // MoleSignal's own roles take the effective service name; no service name at all.
    let mut role = plain.clone();
    role.resource
        .attributes
        .insert("service.name".into(), json!("molesignal"));
    role.attributes
        .insert("molesignal.execution.role".into(), json!("Querier"));

    let mut unnamed = plain.clone();
    unnamed.resource.attributes.clear();

    vec![plain, clashing, role, unnamed]
}

fn all_spans() -> Vec<CanonicalSpan> {
    let mut spans = tricky_spans();
    spans.extend(fixtures::canonical_http_trace());
    spans.extend(fixtures::canonical_grpc_trace());
    spans.extend(fixtures::canonical_sql_trace());
    spans.extend(fixtures::canonical_async_link_trace());
    spans.extend(fixtures::canonical_error_trace());
    spans
}

/// The row holds the fields `into_raw_event` held, in its order, with its values.
#[test]
fn the_row_is_the_event_into_raw_event_made() {
    for span in all_spans() {
        let expected = legacy_raw_event(span.clone());
        let row = SpanRow::new(&span);

        assert_eq!(row.timestamp(), expected.timestamp);
        assert_eq!(
            pairs(&row.to_raw_event()),
            pairs(&expected),
            "{}",
            span.span_id
        );
        assert_eq!(pairs(&span.clone().into_raw_event()), pairs(&expected));
    }
}

/// The usage bytes are those `event_bytes` counts for the event.
#[test]
fn usage_bytes_are_those_of_the_event() {
    for span in all_spans() {
        let expected = event_bytes(&legacy_raw_event(span.clone())).unwrap();

        assert_eq!(
            SpanRow::new(&span).usage_bytes(),
            expected,
            "{}",
            span.span_id
        );
    }
}

/// Nested structures write the JSON text their values would.
#[test]
fn nested_structures_write_the_json_of_their_values() {
    for span in all_spans() {
        let row = SpanRow::new(&span);

        for (key, cell) in row.cells() {
            if let Cell::Nested(nested) = cell {
                let mut text = Vec::new();
                nested.write_json(&mut text);

                assert_eq!(
                    String::from_utf8(text).unwrap(),
                    cell.to_value().to_string(),
                    "{key}"
                );
                assert_eq!(nested.is_array(), cell.to_value().is_array());
            }
        }
    }
}

/// The fields read by name are those of the event.
#[test]
fn fields_read_by_name_are_those_of_the_event() {
    for span in all_spans() {
        let event = legacy_raw_event(span.clone());
        let row = SpanRow::new(&span);

        for name in [
            "trace_id",
            "span_id",
            "parent_span_id",
            "service.name",
            "status_code",
            "duration_ns",
            "start_time_unix_nano",
            "big",
            "negative",
            "host.name",
        ] {
            assert_eq!(SpanFields::text(&row, name), SpanFields::text(&event, name));
            assert_eq!(
                SpanFields::integer(&row, name),
                SpanFields::integer(&event, name)
            );
            assert_eq!(
                SpanFields::unsigned(&row, name),
                SpanFields::unsigned(&event, name)
            );
        }
    }
}
