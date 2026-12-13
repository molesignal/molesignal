// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! The row a span is stored as, read from the span in place.
//!
//! The storage contract keeps the full nested structure and also copies commonly used standard
//! dimensions into top-level columns, staying compatible with existing trace queries, the Tantivy
//! exact index and the service graph. [`SpanRow`] lists those fields by name, in the order and with
//! the values [`CanonicalSpan::into_raw_event`] gives them, but borrows them from the span: the
//! columnar trace path builds its columns from it without a JSON map per span.
//!
//! The order: the span's own fields, the Resource attributes, the span attributes, `service.name`
//! when neither set has it, then the nested structures and the bookkeeping fields. A name that is
//! already there keeps its place and takes the later value, as a JSON map insert does.

use std::{borrow::Cow, io};

use domain::intake::{RawEvent, SpanFields};
use kernel::time::TimestampMicros;
use serde::{
    Serialize, Serializer,
    ser::{SerializeMap, SerializeStruct},
};
use serde_json::{Map, Number, Value};

use super::{
    CanonicalEvent, CanonicalLink, CanonicalResource, CanonicalScope, CanonicalSpan,
    effective_service_name,
};

/// The span's own fields, which the attributes of either set may replace.
const SPAN_FIELDS: [&str; 12] = [
    "trace_id",
    "span_id",
    "parent_span_id",
    "trace_flags",
    "trace_state",
    "name",
    "kind",
    "start_time_unix_nano",
    "end_time_unix_nano",
    "duration_ns",
    "status_code",
    "status_message",
];

const SERVICE_NAME: &str = "service.name";

/// One field's value in a [`SpanRow`].
#[derive(Debug, Clone)]
pub enum Cell<'a> {
    Text(Cow<'a, str>),
    Number(Number),
    Bool(bool),
    /// An attribute's value as it was sent.
    Value(&'a Value),
    /// A small value made for the row: the sampling reason and the partial reasons.
    Owned(Value),
    /// A nested structure, stored as its JSON.
    Nested(Nested<'a>),
}

/// The nested structures a span row keeps whole.
#[derive(Debug, Clone, Copy)]
pub enum Nested<'a> {
    Resource(&'a CanonicalResource),
    Scope(&'a CanonicalScope),
    Attributes(&'a std::collections::BTreeMap<String, Value>),
    Events(&'a [CanonicalEvent]),
    Links(&'a [CanonicalLink]),
}

impl Nested<'_> {
    /// Whether its JSON is an array; otherwise it is an object.
    pub fn is_array(&self) -> bool {
        matches!(self, Self::Events(_) | Self::Links(_))
    }

    /// Its compact JSON, written to `out`.
    pub fn write_json(&self, out: &mut Vec<u8>) {
        let written = match self {
            Self::Resource(resource) => serde_json::to_writer(&mut *out, resource),
            Self::Scope(scope) => serde_json::to_writer(&mut *out, scope),
            Self::Attributes(attributes) => serde_json::to_writer(&mut *out, attributes),
            Self::Events(events) => serde_json::to_writer(&mut *out, events),
            Self::Links(links) => serde_json::to_writer(&mut *out, links),
        };

        // Maps keyed by strings and plain values: writing to memory cannot fail.
        debug_assert!(written.is_ok());
    }

    fn to_value(self) -> Value {
        match self {
            Self::Resource(resource) => serde_json::to_value(resource),
            Self::Scope(scope) => serde_json::to_value(scope),
            Self::Attributes(attributes) => serde_json::to_value(attributes),
            Self::Events(events) => serde_json::to_value(events),
            Self::Links(links) => serde_json::to_value(links),
        }
        .unwrap_or(Value::Null)
    }
}

impl Serialize for Nested<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Resource(resource) => resource.serialize(serializer),
            Self::Scope(scope) => scope.serialize(serializer),
            Self::Attributes(attributes) => attributes.serialize(serializer),
            Self::Events(events) => events.serialize(serializer),
            Self::Links(links) => links.serialize(serializer),
        }
    }
}

impl Cell<'_> {
    /// The value when it is a string.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            Self::Value(value) => value.as_str(),
            Self::Owned(value) => value.as_str(),
            _ => None,
        }
    }

    /// The value when it is a JSON number.
    pub fn as_number(&self) -> Option<&Number> {
        match self {
            Self::Number(number) => Some(number),
            Self::Value(Value::Number(number)) | Self::Owned(Value::Number(number)) => Some(number),
            _ => None,
        }
    }

    /// The value when it is a JSON value as sent or made, not a field of the span itself.
    pub fn as_value(&self) -> Option<&Value> {
        match self {
            Self::Value(value) => Some(value),
            Self::Owned(value) => Some(value),
            _ => None,
        }
    }

    fn to_value(&self) -> Value {
        match self {
            Self::Text(text) => Value::String(text.as_ref().to_owned()),
            Self::Number(number) => Value::Number(number.clone()),
            Self::Bool(value) => Value::Bool(*value),
            Self::Value(value) => (*value).clone(),
            Self::Owned(value) => value.clone(),
            Self::Nested(nested) => nested.to_value(),
        }
    }
}

impl Serialize for Cell<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Text(text) => serializer.serialize_str(text),
            Self::Number(number) => number.serialize(serializer),
            Self::Bool(value) => serializer.serialize_bool(*value),
            Self::Value(value) => value.serialize(serializer),
            Self::Owned(value) => value.serialize(serializer),
            Self::Nested(nested) => nested.serialize(serializer),
        }
    }
}

/// A span's stored row: its fields by name, borrowed from the span where they can be.
#[derive(Debug, Clone)]
pub struct SpanRow<'a> {
    timestamp: TimestampMicros,
    cells: Vec<(&'a str, Cell<'a>)>,
}

impl<'a> SpanRow<'a> {
    pub fn new(span: &'a CanonicalSpan) -> Self {
        let mut row = Self {
            timestamp: TimestampMicros((span.start_time_unix_nano / 1_000) as i64),
            cells: Vec::with_capacity(32 + span.resource.attributes.len() + span.attributes.len()),
        };

        row.push("trace_id", Cell::Text(Cow::Borrowed(&span.trace_id)));
        row.push("span_id", Cell::Text(Cow::Borrowed(&span.span_id)));

        if let Some(parent_span_id) = &span.parent_span_id {
            row.push("parent_span_id", Cell::Text(Cow::Borrowed(parent_span_id)));
        }

        row.push("trace_flags", Cell::Number(span.trace_flags.into()));
        row.push("trace_state", Cell::Text(Cow::Borrowed(&span.trace_state)));
        row.push("name", Cell::Text(Cow::Borrowed(&span.name)));
        row.push("kind", Cell::Number(span.kind.into()));

        row.push(
            "start_time_unix_nano",
            Cell::Number(span.start_time_unix_nano.into()),
        );

        row.push(
            "end_time_unix_nano",
            Cell::Number(span.end_time_unix_nano.into()),
        );

        row.push("duration_ns", Cell::Number(span.duration_ns.into()));
        row.push("status_code", Cell::Text(Cow::Borrowed(&span.status_code)));

        if let Some(status_message) = &span.status_message {
            row.push("status_message", Cell::Text(Cow::Borrowed(status_message)));
        }

        // A Resource attribute can only meet the span's own fields; a span attribute those and
        // the Resource attributes.
        for (key, value) in &span.resource.attributes {
            if SPAN_FIELDS.contains(&key.as_str()) {
                row.set(key, Cell::Value(value));
            } else {
                row.push(key, Cell::Value(value));
            }
        }

        for (key, value) in &span.attributes {
            if SPAN_FIELDS.contains(&key.as_str()) || span.resource.attributes.contains_key(key) {
                row.set(key, Cell::Value(value));
            } else {
                row.push(key, Cell::Value(value));
            }
        }

        let service = match row.get(SERVICE_NAME) {
            Some(cell) => cell.as_str(),
            None => Some("unknown_service"),
        };

        let effective = effective_service_name(
            service,
            row.get("service.namespace").and_then(Cell::as_str),
            row.get("molesignal.execution.role").and_then(Cell::as_str),
        );

        let named = |key: &str| {
            span.resource.attributes.contains_key(key) || span.attributes.contains_key(key)
        };

        // The fields below follow the attributes, so only an attribute of the same name is there
        // before them.
        let add = |row: &mut Self, key: &'a str, cell: Cell<'a>| {
            if named(key) {
                row.set(key, cell);
            } else {
                row.push(key, cell);
            }
        };

        add(&mut row, SERVICE_NAME, Cell::Text(Cow::Owned(effective)));

        add(
            &mut row,
            "resource",
            Cell::Nested(Nested::Resource(&span.resource)),
        );

        add(&mut row, "scope", Cell::Nested(Nested::Scope(&span.scope)));

        add(
            &mut row,
            "attributes",
            Cell::Nested(Nested::Attributes(&span.attributes)),
        );

        add(
            &mut row,
            "events",
            Cell::Nested(Nested::Events(&span.events)),
        );
        add(&mut row, "links", Cell::Nested(Nested::Links(&span.links)));

        add(
            &mut row,
            "dropped_attributes_count",
            Cell::Number(span.dropped_attributes_count.into()),
        );

        add(
            &mut row,
            "dropped_events_count",
            Cell::Number(span.dropped_events_count.into()),
        );

        add(
            &mut row,
            "dropped_links_count",
            Cell::Number(span.dropped_links_count.into()),
        );

        add(
            &mut row,
            "schema_version",
            Cell::Number(span.schema_version.into()),
        );

        add(
            &mut row,
            "semantic_conventions_version",
            Cell::Text(Cow::Borrowed(&span.semantic_conventions_version)),
        );

        add(
            &mut row,
            "sampling_reason",
            Cell::Owned(serde_json::to_value(span.sampling_reason).unwrap_or(Value::Null)),
        );

        add(&mut row, "partial", Cell::Bool(span.partial));

        add(
            &mut row,
            "partial_reasons",
            Cell::Owned(serde_json::to_value(&span.partial_reasons).unwrap_or(Value::Null)),
        );

        add(&mut row, "late", Cell::Bool(span.late));
        add(&mut row, "duplicate", Cell::Bool(span.duplicate));
        add(&mut row, "conflict", Cell::Bool(span.conflict));
        row
    }

    pub fn timestamp(&self) -> TimestampMicros {
        self.timestamp
    }

    /// The fields in row order.
    pub fn cells(&self) -> &[(&'a str, Cell<'a>)] {
        &self.cells
    }

    pub fn get(&self, name: &str) -> Option<&Cell<'a>> {
        self.cells
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, cell)| cell)
    }

    /// The row as the row path's event.
    pub fn to_raw_event(&self) -> RawEvent {
        let mut fields = Map::with_capacity(self.cells.len());

        for (key, cell) in &self.cells {
            fields.insert((*key).to_owned(), cell.to_value());
        }

        RawEvent {
            timestamp: self.timestamp,
            fields,
        }
    }

    /// The row's usage bytes: those of its event's compact JSON, as `event_bytes` counts them.
    pub fn usage_bytes(&self) -> u64 {
        let mut counter = Counter(0);
        let _ = serde_json::to_writer(&mut counter, self);
        counter.0
    }

    fn push(&mut self, key: &'a str, cell: Cell<'a>) {
        self.cells.push((key, cell));
    }

    /// Replaces the value of `key` where it is, or adds it last.
    fn set(&mut self, key: &'a str, cell: Cell<'a>) {
        match self.cells.iter_mut().find(|(name, _)| *name == key) {
            Some(slot) => slot.1 = cell,
            None => self.cells.push((key, cell)),
        }
    }
}

/// Serialized as the row path's [`RawEvent`] is: `{"timestamp":..,"fields":{..}}`.
impl Serialize for SpanRow<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        struct Fields<'r, 'a>(&'r [(&'a str, Cell<'a>)]);

        impl Serialize for Fields<'_, '_> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let mut map = serializer.serialize_map(Some(self.0.len()))?;

                for (key, cell) in self.0 {
                    map.serialize_entry(key, cell)?;
                }

                map.end()
            }
        }

        let mut event = serializer.serialize_struct("RawEvent", 2)?;
        event.serialize_field("timestamp", &self.timestamp)?;
        event.serialize_field("fields", &Fields(&self.cells))?;
        event.end()
    }
}

impl SpanFields for SpanRow<'_> {
    fn timestamp(&self) -> TimestampMicros {
        self.timestamp
    }

    fn text(&self, name: &str) -> Option<&str> {
        self.get(name).and_then(Cell::as_str)
    }

    fn integer(&self, name: &str) -> Option<i64> {
        let number = self.get(name)?.as_number()?;
        number
            .as_i64()
            .or_else(|| number.as_u64().map(|value| value as i64))
    }

    fn unsigned(&self, name: &str) -> Option<u64> {
        self.get(name)?.as_number()?.as_u64()
    }
}

/// Counts the bytes written to it.
struct Counter(u64);

impl io::Write for Counter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 += bytes.len() as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl CanonicalSpan {
    /// The span's stored row as an event: see [`SpanRow`].
    pub fn into_raw_event(self) -> RawEvent {
        SpanRow::new(&self).to_raw_event()
    }
}

#[cfg(test)]
mod tests;
