// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! The five column types of the stream, and how a value becomes one of them: from the JSON rows of a
//! result, or from a record batch the engine produced, by the rules of [`cell_to_json`].

use std::{collections::HashMap, sync::Arc};

use arrow::{
    array::{
        Array, ArrayRef, AsArray, BooleanBuilder, Float64Builder, Int64Builder, NullArray,
        StringBuilder,
    },
    compute::cast,
    datatypes::{DataType, Field, Float64Type, TimeUnit},
};
use kernel::Result;
use serde_json::Value;

use super::{JSON_FIELD, ipc_error};
use crate::infra::query::arrow_json::cell_to_json;

/// What a column is sent as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Null,
    Boolean,
    Int64,
    Float64,
    Utf8,
    /// Each value's JSON text, for what the other kinds cannot hold exactly.
    Json,
}

impl Kind {
    /// What a column of JSON values is sent as, once it has also shown `value`.
    pub(super) fn with(self, value: &Value) -> Self {
        let seen = match value {
            Value::Null => return self,
            Value::Bool(_) => Self::Boolean,
            Value::Number(number) if number.is_i64() => Self::Int64,
            Value::Number(_) => Self::Float64,
            Value::String(_) => Self::Utf8,
            Value::Array(_) | Value::Object(_) => Self::Json,
        };

        match (self, seen) {
            (Self::Null, seen) => seen,
            (held, seen) if held == seen => held,
            (Self::Int64, Self::Float64) | (Self::Float64, Self::Int64) => Self::Float64,
            _ => Self::Json,
        }
    }

    /// What a column of `data_type` is sent as: the kind of every value [`cell_to_json`] gives for
    /// it. A decimal is a number up to 15 digits and text beyond, so it goes as JSON.
    pub(super) fn of(data_type: &DataType) -> Self {
        match data_type {
            DataType::Null => Self::Null,
            DataType::Boolean => Self::Boolean,
            DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::Timestamp(..) => Self::Int64,
            DataType::UInt64 | DataType::Float16 | DataType::Float32 | DataType::Float64 => {
                Self::Float64
            }
            DataType::Dictionary(_, values) => Self::of(values),
            DataType::Decimal32(..)
            | DataType::Decimal64(..)
            | DataType::Decimal128(..)
            | DataType::Decimal256(..)
            | DataType::List(_)
            | DataType::LargeList(_)
            | DataType::ListView(_)
            | DataType::LargeListView(_)
            | DataType::FixedSizeList(..)
            | DataType::Struct(_)
            | DataType::Map(..) => Self::Json,
            // Text, dates, times, and whatever else Arrow writes out as text.
            _ => Self::Utf8,
        }
    }

    fn data_type(self) -> DataType {
        match self {
            Self::Null => DataType::Null,
            Self::Boolean => DataType::Boolean,
            Self::Int64 => DataType::Int64,
            Self::Float64 => DataType::Float64,
            Self::Utf8 | Self::Json => DataType::Utf8,
        }
    }

    pub(super) fn field(self, name: &str) -> Field {
        let field = Field::new(name, self.data_type(), true);

        if self == Self::Json {
            field.with_metadata(HashMap::from([(
                JSON_FIELD.to_string(),
                "true".to_string(),
            )]))
        } else {
            field
        }
    }

    /// `len` JSON values as an array of this kind.
    pub(super) fn array_of_values<'a>(
        self,
        cells: impl Iterator<Item = &'a Value>,
        len: usize,
    ) -> ArrayRef {
        match self {
            Self::Null => Arc::new(NullArray::new(len)),
            Self::Boolean => {
                let mut builder = BooleanBuilder::with_capacity(len);

                cells.for_each(|cell| builder.append_option(cell.as_bool()));
                Arc::new(builder.finish())
            }
            Self::Int64 => {
                let mut builder = Int64Builder::with_capacity(len);

                cells.for_each(|cell| builder.append_option(cell.as_i64()));
                Arc::new(builder.finish())
            }
            Self::Float64 => {
                let mut builder = Float64Builder::with_capacity(len);

                cells.for_each(|cell| builder.append_option(cell.as_f64()));
                Arc::new(builder.finish())
            }
            Self::Utf8 => {
                let mut builder = StringBuilder::new();

                cells.for_each(|cell| builder.append_option(cell.as_str()));
                Arc::new(builder.finish())
            }
            Self::Json => {
                let mut builder = StringBuilder::new();

                cells.for_each(|cell| {
                    builder.append_option((!cell.is_null()).then(|| cell.to_string()))
                });
                Arc::new(builder.finish())
            }
        }
    }

    /// A column the engine produced as an array of this kind, its values those [`cell_to_json`]
    /// gives, each masked by `mask` first when there is one. The common columns are converted as
    /// they are; the rest go value by value.
    pub(super) fn array_of_column(
        self,
        column: &dyn Array,
        mask: Option<&dyn Fn(&mut Value)>,
    ) -> Result<ArrayRef> {
        if mask.is_none() {
            match (self, column.data_type()) {
                (Self::Null, _) => return Ok(Arc::new(NullArray::new(column.len()))),
                (Self::Boolean, DataType::Boolean)
                | (Self::Int64, DataType::Int64)
                | (Self::Utf8, DataType::Utf8) => return Ok(column.slice(0, column.len())),
                (
                    Self::Int64,
                    DataType::Int8
                    | DataType::Int16
                    | DataType::Int32
                    | DataType::UInt8
                    | DataType::UInt16
                    | DataType::UInt32
                    | DataType::Timestamp(TimeUnit::Microsecond, _),
                )
                | (Self::Utf8, DataType::LargeUtf8 | DataType::Utf8View) => {
                    return cast(column, &self.data_type()).map_err(ipc_error);
                }
                (Self::Float64, DataType::Float64) => return Ok(finite(column)),
                _ => {}
            }
        }

        let values = (0..column.len())
            .map(|index| {
                let mut value = cell_to_json(column, index);

                if let Some(mask) = mask {
                    mask(&mut value);
                }

                value
            })
            .collect::<Vec<_>>();

        Ok(self.array_of_values(values.iter(), values.len()))
    }
}

/// A double column with NaN and the infinities taken out: JSON has no way to say them.
fn finite(column: &dyn Array) -> ArrayRef {
    let values = column.as_primitive::<Float64Type>();

    Arc::new(
        values
            .iter()
            .map(|value| value.filter(|value| value.is_finite()))
            .collect::<arrow::array::Float64Array>(),
    )
}
