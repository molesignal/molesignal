// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

use arrow::array::Array;
use domain::stream::{FieldDef, StreamDefinition, StreamIndexType, StreamType};
use kernel::{ids::Id, time::TimestampMicros};
use serde_json::json;
use signals::{
    trace_fixtures,
    trace_normalization::{CanonicalSpan, PartialReason, SamplingReason},
};

use super::*;
use crate::{app::intake::schema::admit, infra::intake::row_columns::rows_to_columns};

fn field(name: &str, data_type: FieldType, nullable: bool) -> FieldDef {
    FieldDef {
        name: name.into(),
        data_type,
        nullable,
        index_type: StreamIndexType::None,
        encrypted: false,
    }
}

/// The row path: each span as its event, measured, checked against the schema, then the buffer
/// columns of the kept events under the extended schema.
fn row_path(
    spans: &[CanonicalSpan],
    schema: &Schema,
) -> (RecordBatch, Vec<usize>, Vec<String>, u64) {
    let events: Vec<_> = spans
        .iter()
        .cloned()
        .map(CanonicalSpan::into_raw_event)
        .collect();

    let sizes: Vec<u64> = events
        .iter()
        .map(|event| domain::intake::usage::event_bytes(event).unwrap())
        .collect();

    let admission = admit(schema, events, StreamType::TRACES);
    let rejected = admission.errors.iter().map(|error| error.index).collect();
    let reasons = admission
        .errors
        .iter()
        .map(|error| error.reason.clone())
        .collect();
    let bytes = admission.positions.iter().map(|&index| sizes[index]).sum();
    let extended = admission.schema.unwrap_or_else(|| schema.clone());

    let stream = StreamDefinition {
        id: Id::new(),
        org_id: Id::from_string("org"),
        name: "traces".into(),
        stream_type: StreamType::TRACES,
        schema: extended,
        retention: None,
        created_at: TimestampMicros(0),
        updated_at: TimestampMicros(0),
    };

    (
        rows_to_columns(&stream, &admission.events, None).unwrap(),
        rejected,
        reasons,
        bytes,
    )
}

fn assert_like_row_path(spans: &[CanonicalSpan], schema: &Schema) -> Decoded {
    let rows: Vec<_> = spans.iter().map(SpanRow::new).collect();
    let decoded = decode(&rows, schema).unwrap();
    let (expected, rejected, reasons, bytes) = row_path(spans, schema);

    let indexes: Vec<_> = decoded.errors.iter().map(|error| error.index).collect();
    let messages: Vec<_> = decoded
        .errors
        .iter()
        .map(|error| error.reason.clone())
        .collect();

    assert_eq!(indexes, rejected);
    assert_eq!(messages, reasons);
    assert_eq!(decoded.collected_bytes, bytes);
    assert_eq!(decoded.columns.num_rows(), expected.num_rows());

    let ours: Vec<_> = decoded
        .columns
        .schema()
        .fields()
        .iter()
        .map(|field| field.name().clone())
        .collect();

    let theirs: Vec<_> = expected
        .schema()
        .fields()
        .iter()
        .map(|field| field.name().clone())
        .collect();

    assert_eq!(ours, theirs);

    for field in expected.schema().fields() {
        let ours = decoded.columns.column_by_name(field.name()).unwrap();
        let theirs = expected.column_by_name(field.name()).unwrap();

        assert_eq!(ours.data_type(), theirs.data_type(), "{}", field.name());
        assert_eq!(ours.as_ref(), theirs.as_ref(), "{}", field.name());
    }

    decoded
}

/// Spans with every kind of value, attributes that meet the span's own fields, and keys only
/// some spans have.
fn varied_spans() -> Vec<CanonicalSpan> {
    let mut spans = trace_fixtures::canonical_http_trace();
    spans.extend(trace_fixtures::canonical_sql_trace());
    spans.extend(trace_fixtures::canonical_async_link_trace());
    spans.extend(trace_fixtures::canonical_error_trace());

    let mut odd = spans[0].clone();
    odd.span_id = "c0ffee0000000001".into();
    odd.status_message = Some("bad \"gateway\"\n中文".into());
    odd.sampling_reason = SamplingReason::TrustedForced;
    odd.mark_partial(PartialReason::AttributeLimit);
    odd.attributes.insert("ratio".into(), json!(0.25));
    odd.attributes.insert("big".into(), json!(u64::MAX));
    odd.attributes.insert("negative".into(), json!(-7));
    odd.attributes
        .insert("nested".into(), json!({"a": [1, null, "x"]}));
    odd.attributes.insert("nothing".into(), Value::Null);
    odd.attributes
        .insert("name".into(), json!("attribute name"));
    odd.attributes
        .insert("late".into(), json!("attribute late"));
    spans.push(odd);

    spans
}

/// A batch on a stream that does not know the fields yet: every field is new.
#[test]
fn spans_on_a_new_stream_decode_as_the_row_path_writes_them() {
    let decoded = assert_like_row_path(&varied_spans(), &Schema { fields: vec![] });

    assert!(decoded.errors.is_empty());
    assert!(decoded.new_fields.contains_key("trace_id"));
}

/// A batch on a stream whose schema it already wrote, and one whose schema disagrees.
#[test]
fn spans_on_a_known_stream_decode_as_the_row_path_writes_them() {
    let spans = varied_spans();
    let rows: Vec<_> = spans.iter().map(SpanRow::new).collect();
    let first = decode(&rows, &Schema { fields: vec![] }).unwrap();

    let mut known = Schema {
        fields: first
            .new_fields
            .iter()
            .map(|(name, data_type)| field(name, *data_type, true))
            .collect(),
    };

    assert_like_row_path(&spans, &known);

    // An Int64 field a float meets is widened.
    let mut widening = known.clone();

    for field in &mut widening.fields {
        if field.name == "ratio" {
            field.data_type = FieldType::Int64;
        }
    }

    let decoded = assert_like_row_path(&spans, &widening);

    assert!(decoded.errors.is_empty());
    assert!(decoded.widened.contains("ratio"));

    // A field typed otherwise rejects the rows that carry it; one that is not nullable rejects the
    // rows without it, the first failing field in schema order naming the reason. (Like the log
    // decoder, only kept rows widen a field, where the row path widens it for rejected rows too.)
    for field in &mut known.fields {
        match field.name.as_str() {
            "http.route" => field.data_type = FieldType::Bool,
            "status_message" => field.nullable = false,
            _ => {}
        }
    }

    let decoded = assert_like_row_path(&spans, &known);

    assert!(!decoded.errors.is_empty());
    assert!(!decoded.kept.is_empty());
}

/// The kept rows are the positions the row path keeps.
#[test]
fn kept_rows_are_those_not_rejected() {
    let spans = varied_spans();
    let schema = Schema {
        fields: vec![field("status_message", FieldType::Utf8, false)],
    };

    let rows: Vec<_> = spans.iter().map(SpanRow::new).collect();
    let decoded = decode(&rows, &schema).unwrap();

    let expected: Vec<_> = spans
        .iter()
        .enumerate()
        .filter(|(_, span)| span.status_message.is_some())
        .map(|(index, _)| index)
        .collect();

    assert_eq!(decoded.kept, expected);
    assert_eq!(decoded.kept.len() + decoded.errors.len(), spans.len());
}
