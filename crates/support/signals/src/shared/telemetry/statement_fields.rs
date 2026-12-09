// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Text-log field formatter that keeps SQL statements on one line.
//!
//! sqlx records the full statement of a slow or logged query as `db.statement`, wrapped in
//! `"\n\n{sql}\n"`, and the SQL literals in this code base are written over several indented
//! lines. The default text formatter prints string fields with `Debug`, so every line break shows
//! up as a literal `\n` in the middle of the log line. [`CompactStatementFields`] formats fields
//! exactly like `DefaultFields`, except that the statement's whitespace runs are collapsed to
//! single spaces.

use std::fmt;

use tracing::field::{Field, Visit};
use tracing_subscriber::{
    field::{MakeVisitor, VisitFmt, VisitOutput},
    fmt::format::{DefaultVisitor, Writer},
};

/// The field sqlx (and OpenTelemetry's database conventions) use for the statement text.
const STATEMENT_FIELD: &str = "db.statement";

/// `DefaultFields` with `db.statement` collapsed to one line.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct CompactStatementFields;

impl<'a> MakeVisitor<Writer<'a>> for CompactStatementFields {
    type Visitor = CompactStatementVisitor<'a>;

    fn make_visitor(&self, target: Writer<'a>) -> Self::Visitor {
        CompactStatementVisitor(DefaultVisitor::new(target, true))
    }
}

pub(super) struct CompactStatementVisitor<'a>(DefaultVisitor<'a>);

impl Visit for CompactStatementVisitor<'_> {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == STATEMENT_FIELD {
            self.0.record_str(field, &collapse_whitespace(value));
        } else {
            self.0.record_str(field, value);
        }
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.0.record_f64(field, value);
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.0.record_i64(field, value);
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.0.record_u64(field, value);
    }

    fn record_i128(&mut self, field: &Field, value: i128) {
        self.0.record_i128(field, value);
    }

    fn record_u128(&mut self, field: &Field, value: u128) {
        self.0.record_u128(field, value);
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.0.record_bool(field, value);
    }

    fn record_bytes(&mut self, field: &Field, value: &[u8]) {
        self.0.record_bytes(field, value);
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.0.record_error(field, value);
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.0.record_debug(field, value);
    }
}

impl VisitOutput<fmt::Result> for CompactStatementVisitor<'_> {
    fn finish(self) -> fmt::Result {
        self.0.finish()
    }
}

impl VisitFmt for CompactStatementVisitor<'_> {
    fn writer(&mut self) -> &mut dyn fmt::Write {
        self.0.writer()
    }
}

/// Trims the text and replaces every run of whitespace with one space.
fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tracing_subscriber::{fmt, prelude::*};

    use super::*;

    #[derive(Clone)]
    struct BufferWriter(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for BufferWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .expect("log buffer lock should not be poisoned")
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn capture(emit: impl FnOnce()) -> String {
        let output = Arc::new(Mutex::new(Vec::new()));
        let writer_output = Arc::clone(&output);
        let subscriber = tracing_subscriber::registry().with(
            fmt::layer()
                .fmt_fields(CompactStatementFields)
                .without_time()
                .with_ansi(false)
                .with_target(false)
                .with_writer(move || BufferWriter(Arc::clone(&writer_output))),
        );

        tracing::subscriber::with_default(subscriber, emit);

        let bytes = output
            .lock()
            .expect("log buffer lock should not be poisoned")
            .clone();
        String::from_utf8(bytes).expect("log output should be UTF-8")
    }

    #[test]
    fn statement_is_written_on_one_line() {
        let sql = "\n\nSELECT version\n               FROM iam_catalog_versions\n              \
                   WHERE catalog_key = 'routes'\n";
        let output = capture(|| {
            tracing::warn!(
                db.statement = sql.to_owned(),
                rows_returned = 1_u64,
                "slow statement"
            );
        });

        assert!(
            output.contains(
                "db.statement=\"SELECT version FROM iam_catalog_versions WHERE catalog_key = \
                 'routes'\" rows_returned=1"
            ),
            "{output}"
        );
    }

    #[test]
    fn other_string_fields_keep_their_whitespace() {
        let output = capture(|| tracing::info!(detail = "a\n  b", "kept"));

        assert!(output.contains("kept detail=\"a\\n  b\""), "{output}");
    }
}
