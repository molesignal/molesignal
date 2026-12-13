// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Span rows straight into the Arrow columns of a trace stream's buffer, by the rules the log
//! decoder applies to a request body (see `decode.rs`): the same type checks and rejections, the
//! same new fields and widened Int64 fields, the same column order. A row's values come from the
//! span itself ([`SpanRow`]), nested structures written as JSON once, into their column.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
};

use arrow::{
    array::{ArrayRef, RecordBatch, TimestampMicrosecondBuilder},
    datatypes::{Field, Schema as ArrowSchema},
};
use domain::{
    intake::IntakeError,
    stream::{FieldType, Schema},
};
use kernel::{Error, Result};
use serde_json::{Number, Value};
use signals::trace_normalization::{Cell, SpanRow};

use super::super::decode::{
    TIMESTAMP_FIELD,
    data::{Data, timestamp_type},
};

/// What a batch of span rows decodes to.
pub(crate) struct Decoded {
    /// `_timestamp`, then the schema's fields in order, then the new fields by name.
    pub columns: RecordBatch,
    /// Fields the schema lacks, with the type their first kept value gave them.
    pub new_fields: BTreeMap<String, FieldType>,
    /// Int64 fields of the schema that a kept value widened to Float64.
    pub widened: BTreeSet<String>,
    /// Rejected rows, by their position in the batch.
    pub errors: Vec<IntakeError>,
    /// Usage bytes of the kept rows.
    pub collected_bytes: u64,
    /// Positions of the kept rows.
    pub kept: Vec<usize>,
}

/// Decodes `rows` against `schema`.
pub(crate) fn decode(rows: &[SpanRow<'_>], schema: &Schema) -> Result<Decoded> {
    let mut decoder = Decoder::new(schema, rows.len());

    for (index, row) in rows.iter().enumerate() {
        decoder.row(index, row);
    }

    decoder.finish()
}

/// What a cell's value is, by the JSON kind the row path would see.
enum Kind<'c> {
    Null,
    Bool(bool),
    Number(&'c Number),
    Text(&'c str),
    Array,
    Object,
}

fn kind<'c>(cell: &'c Cell<'_>) -> Kind<'c> {
    let value = match cell {
        Cell::Text(text) => return Kind::Text(text),
        Cell::Number(number) => return Kind::Number(number),
        Cell::Bool(value) => return Kind::Bool(*value),
        Cell::Nested(nested) if nested.is_array() => return Kind::Array,
        Cell::Nested(_) => return Kind::Object,
        Cell::Value(value) => *value,
        Cell::Owned(value) => value,
    };

    match value {
        Value::Null => Kind::Null,
        Value::Bool(value) => Kind::Bool(*value),
        Value::Number(number) => Kind::Number(number),
        Value::String(text) => Kind::Text(text),
        Value::Array(_) => Kind::Array,
        Value::Object(_) => Kind::Object,
    }
}

/// Why `cell` does not fit a field `name` of `field_type`, in the row path's words; `None` when it
/// fits. Null fits every type, and any number fits an Int64 field, which it may widen.
fn mismatch(name: &str, field_type: FieldType, cell: &Cell<'_>) -> Option<String> {
    let kind = kind(cell);

    let fits = match (field_type, &kind) {
        (_, Kind::Null) | (FieldType::Json, _) => true,
        (FieldType::Bool, Kind::Bool(_)) => true,
        (FieldType::Int64 | FieldType::Float64, Kind::Number(_)) => true,
        (FieldType::Utf8, Kind::Text(_)) => true,
        (FieldType::Timestamp, Kind::Number(number)) => number.as_i64().is_some(),
        _ => false,
    };

    let name_of = |kind: &Kind<'_>| match kind {
        Kind::Null => "Null",
        Kind::Bool(_) => "Bool",
        Kind::Number(_) => "Number",
        Kind::Text(_) => "String",
        Kind::Array => "Array",
        Kind::Object => "Object",
    };

    (!fits).then(|| {
        format!(
            "type mismatch on field `{name}`: expected {field_type:?}, got {}",
            name_of(&kind)
        )
    })
}

/// Whether `cell` turns a field of `field_type` into Float64: an Int64 field and a number that is
/// not an i64.
fn widens(field_type: FieldType, cell: &Cell<'_>) -> bool {
    field_type == FieldType::Int64 && matches!(kind(cell), Kind::Number(number) if !number.is_i64())
}

/// The type a new field takes from its first value.
fn guess(cell: &Cell<'_>) -> FieldType {
    match kind(cell) {
        Kind::Bool(_) => FieldType::Bool,
        Kind::Number(number) if number.is_i64() => FieldType::Int64,
        Kind::Number(_) => FieldType::Float64,
        Kind::Text(_) => FieldType::Utf8,
        Kind::Null | Kind::Array | Kind::Object => FieldType::Json,
    }
}

/// A column being built.
struct Column {
    name: String,
    /// `None` for a new field no kept row has given a value yet.
    field_type: Option<FieldType>,
    nullable: bool,
    /// The field is in the stream's schema.
    known: bool,
    /// Built once the type is known.
    data: Option<Data>,
}

struct Decoder<'r, 'a> {
    columns: Vec<Column>,
    by_name: HashMap<String, usize>,
    /// The column of each cell position in the previous row: span rows list their fields alike.
    predicted: Vec<usize>,
    timestamps: TimestampMicrosecondBuilder,
    kept: Vec<usize>,
    errors: Vec<IntakeError>,
    widened: BTreeSet<String>,
    collected_bytes: u64,
    /// One row's cells by column, cleared after the row.
    staged: Vec<Option<&'r Cell<'a>>>,
    touched: Vec<usize>,
    /// The JSON text of a text column's value.
    json: Vec<u8>,
}

impl<'r, 'a> Decoder<'r, 'a> {
    fn new(schema: &Schema, rows: usize) -> Self {
        let columns: Vec<Column> = schema
            .fields
            .iter()
            .map(|field| Column {
                name: field.name.clone(),
                field_type: Some(field.data_type),
                nullable: field.nullable,
                known: true,
                data: Some(Data::new(field.data_type, field.encrypted)),
            })
            .collect();

        let by_name = columns
            .iter()
            .enumerate()
            .map(|(index, column)| (column.name.clone(), index))
            .collect();

        Self {
            staged: vec![None; columns.len()],
            columns,
            by_name,
            predicted: Vec::new(),
            timestamps: TimestampMicrosecondBuilder::with_capacity(rows),
            kept: Vec::with_capacity(rows),
            errors: Vec::new(),
            widened: BTreeSet::new(),
            collected_bytes: 0,
            touched: Vec::new(),
            json: Vec::new(),
        }
    }

    /// The column of `key`, at `position` among the row's cells; a new column for a new field.
    fn column_of(&mut self, position: usize, key: &str) -> usize {
        if let Some(&column) = self.predicted.get(position)
            && self.columns[column].name == key
        {
            return column;
        }

        let column = match self.by_name.get(key) {
            Some(&column) => column,
            None => {
                self.columns.push(Column {
                    name: key.to_owned(),
                    field_type: None,
                    nullable: true,
                    known: false,
                    data: None,
                });
                self.staged.push(None);
                self.by_name.insert(key.to_owned(), self.columns.len() - 1);
                self.columns.len() - 1
            }
        };

        if position < self.predicted.len() {
            self.predicted[position] = column;
        } else {
            self.predicted.push(column);
        }

        column
    }

    fn row(&mut self, index: usize, row: &'r SpanRow<'a>) {
        for (position, (key, cell)) in row.cells().iter().enumerate() {
            let column = self.column_of(position, key);

            self.staged[column] = Some(cell);
            self.touched.push(column);
        }

        match self.rejection() {
            Some(reason) => self.errors.push(IntakeError { index, reason }),
            None => {
                self.collected_bytes += row.usage_bytes();
                self.keep(row);
                self.kept.push(index);
            }
        }

        for column in self.touched.drain(..) {
            self.staged[column] = None;
        }
    }

    /// Why the staged row is rejected, if it is: the first failing field in schema order, then a
    /// new field whose type an earlier row set.
    fn rejection(&self) -> Option<String> {
        for (column, info) in self.columns.iter().enumerate() {
            if !info.known {
                continue;
            }

            match (self.staged[column], info.field_type) {
                (Some(cell), Some(field_type)) => {
                    if let Some(reason) = mismatch(&info.name, field_type, cell) {
                        return Some(reason);
                    }
                }
                (None, _) if !info.nullable => {
                    return Some(format!("missing non-null field `{}`", info.name));
                }
                _ => {}
            }
        }

        self.touched.iter().find_map(|&column| {
            let info = &self.columns[column];
            let cell = self.staged[column]?;

            match (info.known, info.field_type) {
                (false, Some(field_type)) => mismatch(&info.name, field_type, cell),
                _ => None,
            }
        })
    }

    fn keep(&mut self, row: &SpanRow<'_>) {
        let rows_so_far = self.kept.len();

        for &column in &self.touched {
            let info = &mut self.columns[column];
            let Some(cell) = self.staged[column] else {
                continue;
            };

            match info.field_type {
                None => {
                    let field_type = guess(cell);
                    let mut data = Data::new(field_type, false);

                    data.append_nulls(rows_so_far);
                    info.field_type = Some(field_type);
                    info.data = Some(data);
                }
                // A number an Int64 column cannot hold makes it Float64, rows so far included.
                Some(field_type) if widens(field_type, cell) => {
                    info.field_type = Some(FieldType::Float64);

                    if let Some(data) = info.data.as_mut() {
                        data.widen();
                    }

                    if info.known {
                        self.widened.insert(info.name.clone());
                    }
                }
                Some(_) => {}
            }
        }

        self.timestamps.append_value(row.timestamp().0);

        for (column, info) in self.columns.iter_mut().enumerate() {
            let Some(data) = info.data.as_mut() else {
                continue;
            };

            match self.staged[column] {
                Some(cell) => append(data, cell, &mut self.json),
                None => data.append_nulls(1),
            }
        }
    }

    fn finish(mut self) -> Result<Decoded> {
        let mut fields = vec![Field::new(TIMESTAMP_FIELD, timestamp_type(), false)];
        let mut arrays: Vec<ArrayRef> =
            vec![Arc::new(self.timestamps.finish().with_timezone("UTC"))];
        let mut new_fields = BTreeMap::new();
        let any_kept = !self.kept.is_empty();

        let mut order: Vec<usize> = (0..self.columns.len())
            .filter(|&column| self.columns[column].known)
            .collect();

        let mut fresh: Vec<usize> = (0..self.columns.len())
            .filter(|&column| {
                let info = &self.columns[column];
                !info.known && info.data.is_some() && any_kept
            })
            .collect();

        fresh.sort_by(|left, right| self.columns[*left].name.cmp(&self.columns[*right].name));
        order.extend(fresh);

        for column in order {
            let info = &mut self.columns[column];

            let (Some(field_type), Some(data)) = (info.field_type, info.data.take()) else {
                continue;
            };

            if !info.known {
                new_fields.insert(info.name.clone(), field_type);
            }

            // Nullable whatever the schema says: a null fits every field, as on the row path.
            fields.push(Field::new(&info.name, data.data_type(), true));
            arrays.push(data.finish());
        }

        let columns = RecordBatch::try_new(Arc::new(ArrowSchema::new(fields)), arrays)
            .map_err(|error| Error::internal(format!("span columns: {error}")))?;

        Ok(Decoded {
            columns,
            new_fields,
            widened: self.widened,
            errors: self.errors,
            collected_bytes: self.collected_bytes,
            kept: self.kept,
        })
    }
}

/// Appends a value that fits the column (see [`mismatch`]). A text column takes a string as it is
/// and any other value as its compact JSON.
fn append(data: &mut Data, cell: &Cell<'_>, json: &mut Vec<u8>) {
    let kind = kind(cell);

    if matches!(kind, Kind::Null) {
        data.append_nulls(1);
        return;
    }

    match data {
        Data::Bool(_) => match kind {
            Kind::Bool(value) => data.append_bool(value),
            _ => data.append_nulls(1),
        },
        Data::Int64(_) | Data::Timestamp(_) => match kind {
            Kind::Number(number) => match number.as_i64() {
                Some(value) => data.append_i64(value),
                None => data.append_nulls(1),
            },
            _ => data.append_nulls(1),
        },
        Data::Float64(_) => match kind {
            Kind::Number(number) => match number.as_f64() {
                Some(value) => data.append_f64(value),
                None => data.append_nulls(1),
            },
            _ => data.append_nulls(1),
        },
        Data::Text(_) => {
            if let Kind::Text(text) = kind {
                data.append_text(text);
                return;
            }

            json.clear();

            match cell {
                Cell::Nested(nested) => nested.write_json(json),
                other => {
                    let _ = serde_json::to_writer(&mut *json, other);
                }
            }

            data.append_text(std::str::from_utf8(json).unwrap_or_default());
        }
    }
}

#[cfg(test)]
mod tests;
