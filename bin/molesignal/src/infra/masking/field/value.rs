// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! One value masked by one algorithm: a keyed hash, or the text with part of it replaced.

use contracts::canonical_json_bytes;
use domain::masking::FieldMaskingAlgorithm;
use kernel::ids::Id;
use postgres::cipher::CipherRootKey;

pub(super) fn mask_value(
    value: &mut serde_json::Value,
    algorithm: &FieldMaskingAlgorithm,
    root_key: &CipherRootKey,
    org_id: &Id,
) {
    if value.is_null() {
        return;
    }

    if matches!(algorithm, FieldMaskingAlgorithm::Hash) {
        let input = match &*value {
            serde_json::Value::String(text) => text.as_bytes().to_vec(),
            other => canonical_json_bytes(other),
        };

        *value = serde_json::Value::String(root_key.org_hmac_sha256(&org_id.0, &input));
        return;
    }

    let input = match &*value {
        serde_json::Value::String(text) => text.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    };

    *value = serde_json::Value::String(mask_text(&input, algorithm));
}

pub(super) fn mask_text(input: &str, algorithm: &FieldMaskingAlgorithm) -> String {
    let chars = input.chars().collect::<Vec<_>>();

    match algorithm {
        FieldMaskingAlgorithm::Full { replacement } => replacement.clone(),
        FieldMaskingAlgorithm::Range {
            start,
            end,
            replacement,
        } => replace_range(&chars, *start, *end, replacement),
        FieldMaskingAlgorithm::Inner {
            prefix_chars,
            suffix_chars,
            replacement,
        } => {
            if prefix_chars.saturating_add(*suffix_chars) >= chars.len() {
                replacement.clone()
            } else {
                replace_range(
                    &chars,
                    *prefix_chars,
                    chars.len() - *suffix_chars,
                    replacement,
                )
            }
        }
        FieldMaskingAlgorithm::Outer {
            start,
            end,
            replacement,
        } => {
            let start = (*start).min(chars.len());
            let end = (*end).min(chars.len()).max(start);
            let visible = chars[start..end].iter().collect::<String>();
            format!("{replacement}{visible}{replacement}")
        }
        FieldMaskingAlgorithm::Hash => unreachable!("hash is handled before text masking"),
    }
}

fn replace_range(chars: &[char], start: usize, end: usize, replacement: &str) -> String {
    let start = start.min(chars.len());
    let end = end.min(chars.len()).max(start);

    if start == end {
        return replacement.to_string();
    }

    let mut output = chars[..start].iter().collect::<String>();
    output.push_str(replacement);
    output.extend(&chars[end..]);
    output
}
