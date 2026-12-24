// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! The text of logs: the field a log says its message in, and the codec of the columns a
//! full-text query scans.

use serde::{Deserialize, Serialize};

use super::{FieldDef, Schema};

/// The fields a log says its message in, in the order they are looked for: those of the Logs page
/// first.
pub const MESSAGE_FIELDS: &[&str] = &[
    "message", "body", "summary", "log", "event", "error", "msg", "content", "text",
];

/// Logs: the codec of the columns a full-text query scans, the message field (see
/// [`Schema::message_field`]) and the `ngram` fields. Every other column is zstd.
///
/// LZ4 by default, as ClickHouse stores text: on the logs benchmark a scan of the text took 29%
/// less time without indexes and 24% less with them than in zstd, and the stored data was 52% and
/// 28% larger. zstd keeps it smaller, for streams that are kept long and seldom searched.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextCompression {
    #[default]
    Lz4,
    Zstd,
}

impl Schema {
    /// The field for a meaning: one named exactly as one of `names`, in their order, or else one
    /// whose name has the same letters and digits (`log.level`, `log_level` and `logLevel` are one
    /// name).
    pub fn find_field(&self, names: &[&str]) -> Option<&FieldDef> {
        let exact = names
            .iter()
            .find_map(|name| self.fields.iter().find(|field| field.name == *name));

        let loose = || {
            names.iter().find_map(|name| {
                let wanted = plain(name);

                self.fields
                    .iter()
                    .find(|field| plain(&field.name) == wanted)
            })
        };

        exact.or_else(loose)
    }

    /// The field a log says its message in: the first of [`MESSAGE_FIELDS`] the schema has.
    pub fn message_field(&self) -> Option<&FieldDef> {
        self.find_field(MESSAGE_FIELDS)
    }
}

/// Letters and digits alone, in lower case.
fn plain(name: &str) -> String {
    name.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|character| character.to_ascii_lowercase())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::stream::{FieldType, StreamIndexType};

    fn schema(names: &[&str]) -> Schema {
        Schema {
            fields: names
                .iter()
                .map(|name| FieldDef {
                    name: (*name).into(),
                    data_type: FieldType::Utf8,
                    nullable: true,
                    index_type: StreamIndexType::None,
                    encrypted: false,
                })
                .collect(),
        }
    }

    fn found<'a>(schema: &'a Schema, names: &[&str]) -> Option<&'a str> {
        schema.find_field(names).map(|field| field.name.as_str())
    }

    #[test]
    fn a_field_is_found_by_its_exact_name_first_then_by_its_letters() {
        let fields = schema(&["_timestamp", "Body", "log.level", "message"]);

        assert_eq!(found(&fields, MESSAGE_FIELDS), Some("message"));
        assert_eq!(found(&fields, &["level", "log_level"]), Some("log.level"));

        // Named another way, a field is still found by its letters.
        let fields = schema(&["_timestamp", "Body", "LogLevel"]);

        assert_eq!(found(&fields, MESSAGE_FIELDS), Some("Body"));
        assert_eq!(found(&fields, &["level", "log_level"]), Some("LogLevel"));
        assert!(schema(&["_timestamp"]).message_field().is_none());
    }

    #[test]
    fn text_is_lz4_unless_a_stream_says_zstd() {
        assert_eq!(TextCompression::default(), TextCompression::Lz4);
        assert_eq!(
            serde_json::from_str::<TextCompression>("\"zstd\"").unwrap(),
            TextCompression::Zstd
        );
    }
}
