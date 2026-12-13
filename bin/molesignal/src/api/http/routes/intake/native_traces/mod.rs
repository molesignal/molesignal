// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Native trace intake (`POST /api/v1/intake/traces/{stream}`): records are read as canonical
//! spans and take the OTLP intake's way in ([`submit_traces`]), so tail sampling decides on them,
//! every kept trace gets its summary, and APM counts them.
//!
//! The response reports what is known before the hand-off: records that are not a span the trace
//! store takes ([`record::span_of`]) and spans over the size limit, each at its place in the
//! request. A stream's realtime pipeline runs after tail sampling, where the sender already has
//! its answer, so its failures are only logged. A full queue refuses the whole request with a
//! retryable `503`, and nothing of it is taken.

use axum::body::Bytes;
use domain::{
    iam::IamContext,
    intake::{IntakeError, IntakeResult},
    stream::{is_reserved_system_stream, validate_stream_name},
};
use kernel::{Error, Result};
use serde_json::Value;
use signals::{trace_context::TraceContext, trace_normalization::CanonicalSpan};

use super::otlp::submit_traces;
use crate::api::AppState;

mod record;

/// Why a span the trace intake queue refuses for its size is refused.
const OVERSIZED: &str = "the span exceeds the trace candidate size limit after attribute limits \
                         were applied; reduce attribute, event or link sizes";

/// Takes the records of a native trace request (a JSON array of objects, or one object) that
/// describe spans, and hands those to tail sampling.
pub(super) async fn intake_native_traces(
    state: &AppState,
    ctx: &IamContext,
    trace_context: &TraceContext,
    stream: String,
    body: Bytes,
) -> Result<IntakeResult> {
    if is_reserved_system_stream(&stream) {
        return Err(Error::forbidden(
            "`_molesignal` is a protected system stream",
        ));
    }

    validate_stream_name(&stream)?;

    let bytes = body.len();

    let read = tokio::task::spawn_blocking(move || read_spans(&body))
        .await
        .map_err(|error| Error::internal(format!("intake body join: {error}")))??;

    let ReadSpans {
        total,
        spans,
        places,
        mut errors,
    } = read;

    if !spans.is_empty() {
        let submission =
            submit_traces(state, ctx, stream, spans, bytes, trace_context, false).await?;

        errors.extend(submission.refused.into_iter().map(|place| IntakeError {
            index: places[place],
            reason: OVERSIZED.into(),
        }));

        errors.sort_by_key(|error| error.index);
    }

    Ok(IntakeResult {
        accepted: total - errors.len(),
        rejected: errors.len(),
        errors,
    })
}

/// The spans a request body describes.
#[derive(Debug)]
struct ReadSpans {
    /// Records in the request.
    total: usize,
    spans: Vec<CanonicalSpan>,
    /// The place in the request of each span.
    places: Vec<usize>,
    /// Records that describe no span, by their place.
    errors: Vec<IntakeError>,
}

fn read_spans(body: &[u8]) -> Result<ReadSpans> {
    let records = match serde_json::from_slice(body)
        .map_err(|error| Error::invalid(format!("intake body: {error}")))?
    {
        Value::Array(records) => records,
        record @ Value::Object(_) => vec![record],
        _ => return Err(Error::invalid("intake body must be array or object")),
    };

    let mut read = ReadSpans {
        total: records.len(),
        spans: Vec::with_capacity(records.len()),
        places: Vec::with_capacity(records.len()),
        errors: Vec::new(),
    };

    for (index, record) in records.into_iter().enumerate() {
        match record::span_of(record) {
            Ok(span) => {
                read.spans.push(span);
                read.places.push(index);
            }
            Err(reason) => read.errors.push(IntakeError { index, reason }),
        }
    }

    Ok(read)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_that_describe_no_span_are_reported_at_their_place() {
        let body = br#"[
            {"trace_id":"4bf92f3577b34da6a3ce929d0e0e4736","span_id":"00f067aa0ba902b7",
             "name":"a","start_time_unix_nano":1,"end_time_unix_nano":2},
            {"trace_id":"t1","span_id":"a","name":"b"},
            {"trace_id":"4bf92f3577b34da6a3ce929d0e0e4736","span_id":"00f067aa0ba902b8",
             "name":"c","start_time_unix_nano":1,"duration_ns":2}
        ]"#;

        let read = read_spans(body).unwrap();

        assert_eq!(read.total, 3);
        assert_eq!(read.places, vec![0, 2]);
        assert_eq!(read.errors.len(), 1);
        assert_eq!(read.errors[0].index, 1);
    }

    #[test]
    fn one_object_is_one_record_and_anything_else_is_refused() {
        let one = br#"{"trace_id":"4bf92f3577b34da6a3ce929d0e0e4736","span_id":"00f067aa0ba902b7",
            "name":"a","start_time_unix_nano":1,"end_time_unix_nano":2}"#;

        assert_eq!(read_spans(one).unwrap().spans.len(), 1);
        assert!(matches!(read_spans(b"3"), Err(Error::InvalidArgument(_))));
        assert!(matches!(read_spans(b"[{"), Err(Error::InvalidArgument(_))));
    }
}
