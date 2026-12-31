// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! A query result as an Arrow IPC stream (`application/vnd.apache.arrow.stream`), the form the web
//! console reads it in. `contracts/query-arrow/` holds streams written both ways and what they say.
//!
//! The columns are of five types, whatever the engine produced, and a reader that turns an `Int64`
//! into the nearest double and parses the marked fields has the values the JSON answer has:
//!
//! | Values | Arrow type |
//! |---|---|
//! | none | `Null` |
//! | booleans | `Boolean` |
//! | integers, timestamps (in microseconds) | `Int64` |
//! | other numbers | `Float64`, NaN and the infinities as null |
//! | text, dates, times | `Utf8` |
//! | anything else: decimals, lists, structs, maps, masked values, a mix of kinds | `Utf8` holding each value's JSON text, the field marked `molesignal.json = "true"` |
//!
//! A result already in JSON rows ([`encode`]) takes each column's type from its values, and its
//! schema's `molesignal.query` metadata holds `scannedRows`, `duration` and, for a federated query,
//! `federation`. The batches of a running query ([`encode_batches`]) take the type from the Arrow
//! type the rules of [`super::arrow_json`] give; the schema metadata holds `scannedRows`, and a
//! batch of no rows just before the end of the stream says `duration` in its message's custom
//! metadata under the same key.

mod batches;
mod kind;
mod rows;
mod stats;

#[cfg(test)]
mod batch_tests;
#[cfg(test)]
mod tests;

use kernel::Error;

pub use self::{
    batches::{Finished, encode_batches},
    rows::{Messages, encode},
};

/// The media type of the stream.
pub const CONTENT_TYPE: &str = "application/vnd.apache.arrow.stream";

/// The metadata key that holds what is known of the query besides its rows.
pub const QUERY_METADATA: &str = "molesignal.query";

/// The field metadata key that marks a column of JSON text.
pub const JSON_FIELD: &str = "molesignal.json";

fn ipc_error(error: arrow::error::ArrowError) -> Error {
    Error::internal(format!(
        "query result cannot be written as Arrow IPC: {error}"
    ))
}
