// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! A decoded column's builder, and the type rules a value meets on its way in.

use std::sync::Arc;

use arrow::{
    array::{
        ArrayRef, BooleanBuilder, Float64Builder, Int64Builder, StringBuilder,
        TimestampMicrosecondBuilder,
    },
    datatypes::{DataType, TimeUnit},
};
use domain::{masking::Masker, stream::FieldType};
use simd_json::{
    ValueType,
    prelude::{TypedValue, ValueAsScalar},
    tape::Value,
};

use super::super::json_text::write_value;

/// One column's values as they are appended.
pub(in crate::app::intake::columnar) enum Data {
    Bool(BooleanBuilder),
    Int64(Int64Builder),
    Float64(Float64Builder),
    Timestamp(TimestampMicrosecondBuilder),
    /// Utf8 and Json fields, and every encrypted field: a string as it is, any other value as its
    /// compact JSON. An encrypted field's text is what the sink encrypts.
    Text(StringBuilder),
}

impl Data {
    pub(in crate::app::intake::columnar) fn new(field_type: FieldType, encrypted: bool) -> Self {
        if encrypted {
            return Self::Text(StringBuilder::new());
        }

        match field_type {
            FieldType::Bool => Self::Bool(BooleanBuilder::new()),
            FieldType::Int64 => Self::Int64(Int64Builder::new()),
            FieldType::Float64 => Self::Float64(Float64Builder::new()),
            FieldType::Timestamp => Self::Timestamp(TimestampMicrosecondBuilder::new()),
            FieldType::Utf8 | FieldType::Json => Self::Text(StringBuilder::new()),
        }
    }

    pub(in crate::app::intake::columnar) fn data_type(&self) -> DataType {
        match self {
            Self::Bool(_) => DataType::Boolean,
            Self::Int64(_) => DataType::Int64,
            Self::Float64(_) => DataType::Float64,
            Self::Timestamp(_) => timestamp_type(),
            Self::Text(_) => DataType::Utf8,
        }
    }

    pub(in crate::app::intake::columnar) fn append_nulls(&mut self, rows: usize) {
        match self {
            Self::Bool(builder) => builder.append_nulls(rows),
            Self::Int64(builder) => builder.append_nulls(rows),
            Self::Float64(builder) => builder.append_nulls(rows),
            Self::Timestamp(builder) => builder.append_nulls(rows),
            Self::Text(builder) => builder.append_nulls(rows),
        }
    }

    /// An Int64 column as Float64, its values so far converted; any other column is left as it is.
    pub(in crate::app::intake::columnar) fn widen(&mut self) {
        if let Self::Int64(builder) = self {
            let integers = builder.finish();
            let mut floats = Float64Builder::with_capacity(integers.len());

            for value in &integers {
                floats.append_option(value.map(|value| value as f64));
            }

            *self = Self::Float64(floats);
        }
    }

    pub(in crate::app::intake::columnar) fn append_text(&mut self, text: &str) {
        if let Self::Text(builder) = self {
            builder.append_value(text);
        }
    }

    pub(in crate::app::intake::columnar) fn append_bool(&mut self, value: bool) {
        if let Self::Bool(builder) = self {
            builder.append_value(value);
        }
    }

    /// An integer, into an Int64 or Timestamp column; a Float64 column takes it as a float.
    pub(in crate::app::intake::columnar) fn append_i64(&mut self, value: i64) {
        match self {
            Self::Int64(builder) => builder.append_value(value),
            Self::Timestamp(builder) => builder.append_value(value),
            Self::Float64(builder) => builder.append_value(value as f64),
            _ => {}
        }
    }

    pub(in crate::app::intake::columnar) fn append_f64(&mut self, value: f64) {
        if let Self::Float64(builder) = self {
            builder.append_value(value);
        }
    }

    /// Appends a value that fits the column (see [`mismatch`]), its strings masked by `masker`.
    pub(super) fn append(
        &mut self,
        value: &Value<'_, '_>,
        masker: Option<&Masker>,
        json: &mut String,
    ) {
        if value.value_type() == ValueType::Null {
            self.append_nulls(1);
            return;
        }

        match self {
            Self::Bool(builder) => builder.append_option(value.as_bool()),
            Self::Int64(builder) => builder.append_option(value.as_i64()),
            Self::Float64(builder) => builder.append_option(number(value)),
            Self::Timestamp(builder) => builder.append_option(value.as_i64()),
            Self::Text(builder) => match (value.as_str(), masker) {
                (Some(text), Some(masker)) => builder.append_value(masker.mask_str(text)),
                (Some(text), None) => builder.append_value(text),
                (None, _) => {
                    json.clear();
                    write_value(json, value, masker);
                    builder.append_value(json.as_str());
                }
            },
        }
    }

    pub(in crate::app::intake::columnar) fn finish(self) -> ArrayRef {
        match self {
            Self::Bool(mut builder) => Arc::new(builder.finish()),
            Self::Int64(mut builder) => Arc::new(builder.finish()),
            Self::Float64(mut builder) => Arc::new(builder.finish()),
            Self::Timestamp(mut builder) => Arc::new(builder.finish().with_timezone("UTC")),
            Self::Text(mut builder) => Arc::new(builder.finish()),
        }
    }
}

pub(in crate::app::intake::columnar) fn timestamp_type() -> DataType {
    DataType::Timestamp(TimeUnit::Microsecond, Some("UTC".into()))
}

/// Why `value` does not fit a field `name` of `field_type`, in the row path's words; `None` when
/// it fits. Null fits every type, and any number fits an Int64 field, which it may widen (see
/// [`widens`]).
pub(super) fn mismatch(name: &str, field_type: FieldType, value: &Value<'_, '_>) -> Option<String> {
    let kind = value.value_type();

    let fits = match (field_type, kind) {
        (_, ValueType::Null) | (FieldType::Json, _) => true,
        (FieldType::Bool, ValueType::Bool) => true,
        (FieldType::Int64, ValueType::I64 | ValueType::U64 | ValueType::F64) => true,
        (FieldType::Float64, ValueType::I64 | ValueType::U64 | ValueType::F64) => true,
        (FieldType::Utf8, ValueType::String) => true,
        (FieldType::Timestamp, ValueType::I64 | ValueType::U64) => value.as_i64().is_some(),
        _ => false,
    };

    (!fits).then(|| {
        format!(
            "type mismatch on field `{name}`: expected {field_type:?}, got {}",
            type_name(kind)
        )
    })
}

/// Whether `value` turns a field of `field_type` into Float64, as on the row path: an Int64 field
/// and a number that is not an i64.
pub(super) fn widens(field_type: FieldType, value: &Value<'_, '_>) -> bool {
    let number = match value.value_type() {
        ValueType::F64 => true,
        ValueType::U64 => value.as_i64().is_none(),
        _ => false,
    };

    field_type == FieldType::Int64 && number
}

/// The type a new field takes from its first value. simd-json reads a non-negative integer as U64;
/// like `serde_json`, an integer that fits an i64 is an Int64 whatever its sign.
pub(super) fn guess(value: &Value<'_, '_>) -> FieldType {
    match value.value_type() {
        ValueType::Bool => FieldType::Bool,
        ValueType::I64 | ValueType::U64 if value.as_i64().is_some() => FieldType::Int64,
        ValueType::U64 | ValueType::F64 => FieldType::Float64,
        ValueType::String => FieldType::Utf8,
        _ => FieldType::Json,
    }
}

fn number(value: &Value<'_, '_>) -> Option<f64> {
    match value.value_type() {
        ValueType::I64 => value.as_i64().map(|number| number as f64),
        ValueType::U64 => value.as_u64().map(|number| number as f64),
        ValueType::F64 => value.as_f64(),
        _ => None,
    }
}

fn type_name(kind: ValueType) -> &'static str {
    match kind {
        ValueType::Null => "Null",
        ValueType::Bool => "Bool",
        ValueType::String => "String",
        ValueType::Array => "Array",
        ValueType::Object => "Object",
        _ => "Number",
    }
}
