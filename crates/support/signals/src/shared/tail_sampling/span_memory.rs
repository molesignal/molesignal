// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! What a held span takes in memory: the struct, its strings, and the nodes of its attribute maps,
//! which weigh more than the text in them. Counted from the span's shape without writing anything,
//! since it runs once for every span taken in.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::shared::trace_normalization::CanonicalSpan;

/// Entries of one node of a `BTreeMap`; a node is allocated whole, however few it holds.
const NODE_ENTRIES: usize = 11;

/// Entries a node holds after a split, which is how nodes past the first are filled.
const SPLIT_ENTRIES: usize = 6;

const NODE_BYTES: usize = NODE_ENTRIES * size_of::<(String, Value)>() + 2 * size_of::<usize>();

/// The memory `span` takes, its heap allocations included, about.
pub fn span_bytes(span: &CanonicalSpan) -> usize {
    let texts = [
        &span.trace_id,
        &span.span_id,
        &span.trace_state,
        &span.name,
        &span.status_code,
        &span.scope.name,
        &span.scope.version,
        &span.semantic_conventions_version,
    ]
    .into_iter()
    .map(String::len)
    .sum::<usize>();

    let optional_texts = [
        &span.parent_span_id,
        &span.status_message,
        &span.resource.schema_url,
        &span.scope.schema_url,
    ]
    .into_iter()
    .flatten()
    .map(String::len)
    .sum::<usize>();

    let events = span
        .events
        .iter()
        .map(|event| size_of_val(event) + event.name.len() + map_bytes(&event.attributes))
        .sum::<usize>();

    let links = span
        .links
        .iter()
        .map(|link| {
            size_of_val(link)
                + link.trace_id.len()
                + link.span_id.len()
                + link.trace_state.len()
                + map_bytes(&link.attributes)
        })
        .sum::<usize>();

    size_of::<CanonicalSpan>()
        + texts
        + optional_texts
        + map_bytes(&span.resource.attributes)
        + map_bytes(&span.scope.attributes)
        + map_bytes(&span.attributes)
        + events
        + links
}

fn map_bytes(map: &BTreeMap<String, Value>) -> usize {
    let nodes = match map.len() {
        0 => 0,
        entries if entries <= NODE_ENTRIES => 1,
        entries => entries.div_ceil(SPLIT_ENTRIES),
    };

    nodes * NODE_BYTES
        + map
            .iter()
            .map(|(name, value)| name.len() + value_bytes(value))
            .sum::<usize>()
}

/// The heap memory of `value`, without the `Value` itself.
fn value_bytes(value: &Value) -> usize {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => 0,
        Value::String(text) => text.len(),
        Value::Array(items) => {
            size_of_val(items.as_slice()) + items.iter().map(value_bytes).sum::<usize>()
        }
        Value::Object(fields) => fields
            .iter()
            .map(|(name, value)| 2 * size_of::<(String, Value)>() + name.len() + value_bytes(value))
            .sum(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::shared::trace_fixtures;

    #[test]
    fn a_span_takes_more_than_its_text() {
        let span = trace_fixtures::canonical_http_trace().remove(0);
        let text = serde_json::to_vec(&span).unwrap().len();

        assert!(span_bytes(&span) > text);
    }

    #[test]
    fn every_attribute_is_counted() {
        let mut span = trace_fixtures::canonical_http_trace().remove(0);
        let before = span_bytes(&span);

        span.attributes
            .insert("stack".into(), json!({"frames": ["x".repeat(5_000)]}));

        assert!(span_bytes(&span) >= before + 5_000);
    }
}
