// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Durations in `config.toml` and `MS_*` variables, written as strings such as `"30s"`,
//! `"500ms"`, `"1h 30m"` or `"7d"`.
//!
//! Use with `#[serde(with = "crate::config::duration")]`. A bare number is refused, so a key
//! never silently changes unit; figment names the key in the error.

use std::{fmt, time::Duration};

use serde::{Deserializer, Serializer, de};

pub fn serialize<S: Serializer>(value: &Duration, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(&humantime::format_duration(*value))
}

pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
    deserializer.deserialize_any(DurationVisitor)
}

/// Parses one duration string; the error says what a valid value looks like.
pub fn parse(text: &str) -> Result<Duration, String> {
    humantime::parse_duration(text.trim()).map_err(|error| {
        format!(
            "invalid duration \"{text}\" ({error}); write it like \"30s\", \"500ms\" or \"24h\""
        )
    })
}

struct DurationVisitor;

impl de::Visitor<'_> for DurationVisitor {
    type Value = Duration;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a duration string such as \"30s\", \"500ms\" or \"24h\"")
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Duration, E> {
        parse(value).map_err(E::custom)
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Duration, E> {
        Err(bare_number(value))
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Duration, E> {
        Err(bare_number(value))
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Duration, E> {
        Err(bare_number(value))
    }
}

fn bare_number<E: de::Error>(value: impl fmt::Display) -> E {
    E::custom(format!(
        "a bare number ({value}) has no unit; write the duration as a string such as \"{value}s\""
    ))
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};

    use super::*;

    #[derive(Debug, Serialize, Deserialize, PartialEq)]
    struct Holder {
        #[serde(with = "super")]
        wait: Duration,
    }

    #[test]
    fn strings_round_trip_through_their_shortest_form() {
        let parsed: Holder = toml::from_str("wait = \"1h 30m\"").unwrap();
        assert_eq!(parsed.wait, Duration::from_secs(5400));
        assert_eq!(
            toml::to_string(&parsed).unwrap().trim(),
            "wait = \"1h 30m\""
        );

        let parsed: Holder = toml::from_str("wait = \"250ms\"").unwrap();
        assert_eq!(parsed.wait, Duration::from_millis(250));
    }

    #[test]
    fn bare_numbers_and_unknown_units_are_refused() {
        let error = toml::from_str::<Holder>("wait = 30")
            .unwrap_err()
            .to_string();
        assert!(error.contains("has no unit"), "{error}");

        let error = toml::from_str::<Holder>("wait = \"30 parsecs\"")
            .unwrap_err()
            .to_string();
        assert!(error.contains("invalid duration"), "{error}");
    }
}
