// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! A record of the native trace intake, read as a [`CanonicalSpan`].
//!
//! The record has the shape of a stored span row: the canonical columns (`trace_id`, `span_id`,
//! `name`, `start_time_unix_nano`, …) at the top, with the span's attributes beside them.
//! `service_name` and `operation_name` are taken for `service.name` and `name`. Top-level keys in a
//! resource namespace (`service.*`, `host.*`, `k8s.*`, …) describe the resource; every other key
//! that is not a canonical column is an attribute of the span. `resource`, `scope`, `attributes`,
//! `events` and `links` may also be given in their canonical nested form.
//!
//! A record that cannot be a span the trace store will take is refused, with the reason: the
//! sender learns it in the response, before the span is handed to tail sampling.

use std::collections::BTreeMap;

use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use signals::trace_normalization::{
    CanonicalResource, CanonicalScope, CanonicalSpan, TraceLimits, sanitize_and_limit_span,
    validate_sink_invariants,
};

/// Top-level key prefixes of the OpenTelemetry resource conventions.
const RESOURCE_PREFIXES: &[&str] = &[
    "service.",
    "deployment.",
    "host.",
    "os.",
    "process.",
    "container.",
    "k8s.",
    "cloud.",
    "faas.",
    "device.",
    "telemetry.sdk.",
    "telemetry.distro.",
    "webengine.",
];

/// Columns the trace store derives itself: whatever a record says of them is not kept.
const DERIVED: &[&str] = &[
    "_timestamp",
    "schema_version",
    "semantic_conventions_version",
    "sampling_reason",
    "partial",
    "partial_reasons",
    "late",
    "duplicate",
    "conflict",
];

/// The span a native record describes, or why it describes none.
pub(super) fn span_of(record: Value) -> Result<CanonicalSpan, String> {
    let Value::Object(mut fields) = record else {
        return Err("a trace record must be a JSON object".into());
    };

    let trace_id = hex_id(&mut fields, "trace_id", 32)?;
    let span_id = hex_id(&mut fields, "span_id", 16)?;
    let name = required_text(&mut fields, &["name", "operation_name"])?;
    let start = timestamp(&mut fields, "start_time_unix_nano")?
        .ok_or("`start_time_unix_nano` is required")?;
    let end = timestamp(&mut fields, "end_time_unix_nano")?;
    let duration = timestamp(&mut fields, "duration_ns")?;

    let end = match (end, duration) {
        (Some(end), _) => end,
        (None, Some(duration)) => start.saturating_add(duration),
        (None, None) => return Err("`end_time_unix_nano` or `duration_ns` is required".into()),
    };

    if end < start {
        return Err("`end_time_unix_nano` is before `start_time_unix_nano`".into());
    }

    let kind = span_kind(fields.remove("kind"))?;
    let mut span = CanonicalSpan::new(trace_id, span_id, name, kind, start, end);

    span.parent_span_id = parent_id(&mut fields)?;
    span.status_code = status_code(fields.remove("status_code"))?;
    span.status_message = optional_text(&mut fields, "status_message")?;
    span.trace_state = optional_text(&mut fields, "trace_state")?.unwrap_or_default();
    span.trace_flags = count(&mut fields, "trace_flags")?;
    span.dropped_attributes_count = count(&mut fields, "dropped_attributes_count")?;
    span.dropped_events_count = count(&mut fields, "dropped_events_count")?;
    span.dropped_links_count = count(&mut fields, "dropped_links_count")?;
    span.resource = nested::<CanonicalResource>(&mut fields, "resource")?.unwrap_or_default();
    span.scope = nested::<CanonicalScope>(&mut fields, "scope")?.unwrap_or_default();
    span.attributes =
        nested::<BTreeMap<String, Value>>(&mut fields, "attributes")?.unwrap_or_default();
    span.events = nested(&mut fields, "events")?.unwrap_or_default();
    span.links = nested(&mut fields, "links")?.unwrap_or_default();

    if let Some(service) = fields.remove("service_name") {
        fields.entry("service.name").or_insert(service);
    }

    for key in DERIVED {
        fields.remove(*key);
    }

    for (key, value) in fields {
        if RESOURCE_PREFIXES
            .iter()
            .any(|prefix| key.starts_with(prefix))
        {
            span.resource.attributes.insert(key, value);
        } else {
            span.attributes.insert(key, value);
        }
    }

    // What the sink would refuse is refused here, while the sender waits for the answer: past
    // tail sampling such a span would hold back the batch it is written with.
    let limits = TraceLimits::default();
    sanitize_and_limit_span(&mut span, limits);
    validate_sink_invariants(&span, limits).map_err(|error| error.to_string())?;

    Ok(span)
}

/// An id of `len` hexadecimal characters, in lower case as OTLP ids are stored.
fn hex_id(fields: &mut Map<String, Value>, key: &str, len: usize) -> Result<String, String> {
    let id = required_text(fields, &[key])?;

    if id.len() != len || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!("`{key}` must be {len} hexadecimal characters"));
    }

    Ok(id.to_ascii_lowercase())
}

/// The parent span id; an empty one, as roots are often written, is no parent.
fn parent_id(fields: &mut Map<String, Value>) -> Result<Option<String>, String> {
    match fields.get("parent_span_id") {
        None | Some(Value::Null) => {
            fields.remove("parent_span_id");
            Ok(None)
        }
        Some(Value::String(id)) if id.is_empty() => {
            fields.remove("parent_span_id");
            Ok(None)
        }
        Some(_) => hex_id(fields, "parent_span_id", 16).map(Some),
    }
}

/// The first of `keys` the record has, as non-empty text.
fn required_text(fields: &mut Map<String, Value>, keys: &[&str]) -> Result<String, String> {
    for key in keys {
        if let Some(text) = optional_text(fields, key)?
            && !text.is_empty()
        {
            return Ok(text);
        }
    }

    Err(format!("`{}` is required", keys[0]))
}

fn optional_text(fields: &mut Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match fields.remove(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(format!("`{key}` must be a string")),
    }
}

/// Nanoseconds since the epoch, or a duration in nanoseconds: an unsigned integer, or one written
/// as a decimal string as OTLP/JSON writes 64-bit integers.
fn timestamp(fields: &mut Map<String, Value>, key: &str) -> Result<Option<u64>, String> {
    let invalid = || format!("`{key}` must be an unsigned integer of nanoseconds");

    match fields.remove(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number.as_u64().map(Some).ok_or_else(invalid),
        Some(Value::String(text)) => text.parse().map(Some).map_err(|_| invalid()),
        Some(_) => Err(invalid()),
    }
}

fn count(fields: &mut Map<String, Value>, key: &str) -> Result<u32, String> {
    match fields.remove(key) {
        None | Some(Value::Null) => Ok(0),
        Some(value) => value
            .as_u64()
            .and_then(|count| u32::try_from(count).ok())
            .ok_or_else(|| format!("`{key}` must be an unsigned 32-bit integer")),
    }
}

/// A nested canonical part, such as `resource` or `events`.
fn nested<T: DeserializeOwned>(
    fields: &mut Map<String, Value>,
    key: &str,
) -> Result<Option<T>, String> {
    match fields.remove(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => serde_json::from_value(value)
            .map(Some)
            .map_err(|error| format!("`{key}` is not in its canonical form: {error}")),
    }
}

/// OTLP's span kind: its number, or its name with or without the `SPAN_KIND_` prefix.
fn span_kind(value: Option<Value>) -> Result<i32, String> {
    const KINDS: [&str; 6] = [
        "UNSPECIFIED",
        "INTERNAL",
        "SERVER",
        "CLIENT",
        "PRODUCER",
        "CONSUMER",
    ];

    let invalid = || "`kind` must be 0..5 or a span kind name such as `SERVER`".to_string();

    match value {
        None | Some(Value::Null) => Ok(0),
        Some(Value::Number(number)) => number
            .as_u64()
            .filter(|kind| *kind < KINDS.len() as u64)
            .map(|kind| kind as i32)
            .ok_or_else(invalid),
        Some(Value::String(name)) => {
            let name = name.to_ascii_uppercase();
            let name = name.strip_prefix("SPAN_KIND_").unwrap_or(&name);

            KINDS
                .iter()
                .position(|kind| *kind == name)
                .map(|kind| kind as i32)
                .ok_or_else(invalid)
        }
        Some(_) => Err(invalid()),
    }
}

/// OTLP's status code as the trace store writes it (`UNSET`, `OK`, `ERROR`): from its name, with
/// or without the `STATUS_CODE_` prefix, or its number.
fn status_code(value: Option<Value>) -> Result<String, String> {
    const CODES: [&str; 3] = ["UNSET", "OK", "ERROR"];

    let invalid = || "`status_code` must be `UNSET`, `OK`, `ERROR` or 0..2".to_string();

    let code = match value {
        None | Some(Value::Null) => return Ok(CODES[0].into()),
        Some(Value::Number(number)) => number
            .as_u64()
            .and_then(|code| CODES.get(code as usize).copied()),
        Some(Value::String(name)) => {
            let name = name.to_ascii_uppercase();
            let name = name.strip_prefix("STATUS_CODE_").unwrap_or(&name);

            CODES.iter().find(|code| **code == name).copied()
        }
        Some(_) => None,
    };

    code.map(str::to_owned).ok_or_else(invalid)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
    const SPAN: &str = "00f067aa0ba902b7";

    fn base() -> Value {
        json!({
            "trace_id": TRACE,
            "span_id": SPAN,
            "name": "GET /checkout",
            "start_time_unix_nano": 1_000,
            "end_time_unix_nano": 3_000,
        })
    }

    fn with(changes: Value) -> Value {
        let mut record = base();
        let fields = record.as_object_mut().unwrap();

        for (key, value) in changes.as_object().unwrap() {
            if value.is_null() {
                fields.remove(key);
            } else {
                fields.insert(key.clone(), value.clone());
            }
        }

        record
    }

    #[test]
    fn a_stored_row_shape_becomes_its_span() {
        let span = span_of(with(json!({
            "parent_span_id": "00F067AA0BA902B8",
            "service.name": "checkout",
            "deployment.environment.name": "prod",
            "http.method": "GET",
            "kind": "SPAN_KIND_SERVER",
            "status_code": "error",
            "_timestamp": 5,
            "sampling_reason": "error",
        })))
        .unwrap();

        assert_eq!(span.parent_span_id.as_deref(), Some("00f067aa0ba902b8"));
        assert_eq!(span.duration_ns, 2_000);
        assert_eq!(span.kind, 2);
        assert_eq!(span.status_code, "ERROR");
        assert_eq!(span.resource.attributes["service.name"], "checkout");
        assert_eq!(
            span.resource.attributes["deployment.environment.name"],
            "prod"
        );
        assert_eq!(span.attributes["http.method"], "GET");
        assert!(!span.attributes.contains_key("_timestamp"));
        assert!(!span.attributes.contains_key("sampling_reason"));
    }

    #[test]
    fn the_seed_aliases_name_the_service_and_the_operation() {
        let span = span_of(with(json!({
            "name": null,
            "operation_name": "checkout.call",
            "service_name": "checkout",
            "parent_span_id": "",
            "end_time_unix_nano": null,
            "duration_ns": "500",
        })))
        .unwrap();

        assert_eq!(span.name, "checkout.call");
        assert_eq!(span.resource.attributes["service.name"], "checkout");
        assert_eq!(span.parent_span_id, None);
        assert_eq!(span.end_time_unix_nano, 1_500);
        assert!(!span.attributes.contains_key("service_name"));
    }

    #[test]
    fn nested_canonical_parts_are_kept_and_flat_attributes_join_them() {
        let span = span_of(with(json!({
            "attributes": { "db.system": "postgresql" },
            "db.operation.name": "SELECT",
            "events": [{ "time_unix_nano": 2_000, "name": "exception" }],
            "resource": { "attributes": { "service.name": "db" } },
        })))
        .unwrap();

        assert_eq!(span.attributes["db.system"], "postgresql");
        assert_eq!(span.attributes["db.operation.name"], "SELECT");
        assert_eq!(span.events[0].name, "exception");
        assert_eq!(span.resource.attributes["service.name"], "db");
    }

    #[test]
    fn a_record_the_trace_store_cannot_take_is_refused_with_its_reason() {
        let cases = [
            (json!("text"), "JSON object"),
            (with(json!({ "trace_id": null })), "`trace_id` is required"),
            (with(json!({ "span_id": "span_0_1" })), "16 hexadecimal"),
            (with(json!({ "name": null })), "`name` is required"),
            (
                with(json!({ "start_time_unix_nano": null })),
                "start_time_unix_nano",
            ),
            (with(json!({ "end_time_unix_nano": null })), "duration_ns"),
            (with(json!({ "end_time_unix_nano": 500 })), "before"),
            (with(json!({ "kind": "SIDEWAYS" })), "`kind`"),
            (with(json!({ "status_code": 7 })), "`status_code`"),
            (with(json!({ "events": [{ "ts_ns": 1 }] })), "`events`"),
        ];

        for (record, reason) in cases {
            let error = span_of(record.clone()).expect_err(&record.to_string());
            assert!(error.contains(reason), "{record}: {error}");
        }
    }
}
