// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Spans worth reporting only once they take a while.
//!
//! One query over local files reads hundreds of small ranges, each in microseconds. A span costs
//! more than such a read, and hundreds of them hide the ones that explain the query. Whoever opens
//! a span like that, and measures what it stands for in another way too, sets
//! `molesignal.trace.report_from_us`: the span is reported once it took that long, or failed.

use std::time::Duration;

use serde_json::{Map, Value};

const REPORT_FROM: &str = "molesignal.trace.report_from_us";

/// Whether a finished span with these fields asked to be left out when brief, was brief and did
/// not fail. What it asked for is taken out of the fields: it says nothing about the operation.
pub(super) fn unremarkable(fields: &mut Map<String, Value>, elapsed: Duration) -> bool {
    let report_from = fields.remove(REPORT_FROM).and_then(|value| value.as_u64());

    report_from.is_some_and(|micros| elapsed < Duration::from_micros(micros)) && !failed(fields)
}

fn failed(fields: &Map<String, Value>) -> bool {
    let text = |name: &str| fields.get(name).and_then(Value::as_str).unwrap_or_default();

    fields.get("error").and_then(Value::as_bool) == Some(true)
        || !text("error.type").is_empty()
        || text("otel.status_code").eq_ignore_ascii_case("error")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn fields(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn a_brief_span_is_left_out_only_when_it_asks_for_it() {
        let brief = Duration::from_micros(40);

        assert!(!unremarkable(&mut fields(json!({})), brief));

        let mut asked = fields(json!({REPORT_FROM: 1_000, "operation": "get"}));
        assert!(unremarkable(&mut asked, brief));
        assert_eq!(asked, fields(json!({"operation": "get"})));
    }

    #[test]
    fn a_slow_or_failed_span_is_reported() {
        let slow = Duration::from_micros(1_000);
        assert!(!unremarkable(
            &mut fields(json!({REPORT_FROM: 1_000})),
            slow
        ));

        for failure in [
            json!({REPORT_FROM: 1_000, "error.type": "timeout"}),
            json!({REPORT_FROM: 1_000, "error": true}),
            json!({REPORT_FROM: 1_000, "otel.status_code": "ERROR"}),
        ] {
            assert!(!unremarkable(&mut fields(failure), Duration::ZERO));
        }
    }
}
