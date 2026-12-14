// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Searching knowledge by section. A file is cut into sections at its headings; a section matches
//! when every word of the query is in it, its headings or the file's path. Each matching section
//! gives one line, the one holding the most words, with the headings it sits under and the lines
//! beside it, so the reader can go straight to it.

use super::outline::{heading, is_fence};

/// At most this many characters of a line are returned.
const LINE_CHARS: usize = 300;
const NEARBY_CHARS: usize = 200;

#[derive(Debug, Clone, PartialEq)]
pub struct SectionMatch {
    /// Counts from 1.
    pub line: usize,
    pub text: String,
    /// The headings the line sits under, outermost first, joined with ` › `.
    pub heading: Option<String>,
    pub before: Option<String>,
    pub after: Option<String>,
    /// Higher is better: words on the line count most, then in the headings, then in the path.
    pub score: u32,
}

/// The words of a query, in lower case, each once.
pub fn query_words(query: &str) -> Vec<String> {
    let mut words = Vec::new();

    for word in query.split_whitespace().map(str::to_lowercase) {
        if !words.contains(&word) {
            words.push(word);
        }
    }

    words
}

/// The sections of a file that match every word.
pub fn search_file(path: &str, content: &str, words: &[String]) -> Vec<SectionMatch> {
    if words.is_empty() {
        return Vec::new();
    }

    let path_lower = path.to_lowercase();
    let lines = content.lines().collect::<Vec<_>>();
    let lowered = lines
        .iter()
        .map(|line| line.to_lowercase())
        .collect::<Vec<_>>();
    let mut matches = Vec::new();

    for section in sections(&lines) {
        let heading_lower = section
            .heading
            .as_deref()
            .unwrap_or_default()
            .to_lowercase();
        let body = &lowered[section.start..section.end];

        let present = |word: &String| {
            path_lower.contains(word.as_str())
                || heading_lower.contains(word.as_str())
                || body.iter().any(|line| line.contains(word.as_str()))
        };

        if !words.iter().all(present) {
            continue;
        }

        let on_line = |index: usize| {
            words
                .iter()
                .filter(|word| lowered[index].contains(word.as_str()))
                .count()
        };

        // The line with the most words, the first of equals; the section's first line when the
        // words are only in its headings or the path.
        let best = (section.start..section.end)
            .max_by_key(|&index| (on_line(index), std::cmp::Reverse(index)))
            .filter(|&index| on_line(index) > 0)
            .unwrap_or(section.start);

        let line_words = on_line(best) as u32;
        let heading_words = count_in(words, &heading_lower);
        let path_words = count_in(words, &path_lower);
        let whole = if line_words as usize == words.len() {
            10
        } else {
            0
        };
        let nearby = |index: usize| {
            (section.start..section.end)
                .contains(&index)
                .then(|| lines[index].trim())
                .filter(|line| !line.is_empty())
                .map(|line| clip(line, NEARBY_CHARS))
        };

        matches.push(SectionMatch {
            line: best + 1,
            text: clip(lines[best], LINE_CHARS),
            heading: section.heading.clone(),
            before: best.checked_sub(1).and_then(nearby),
            after: nearby(best + 1),
            score: line_words * 10 + heading_words * 4 + path_words * 2 + whole,
        });
    }

    matches
}

fn count_in(words: &[String], text: &str) -> u32 {
    words
        .iter()
        .filter(|word| text.contains(word.as_str()))
        .count() as u32
}

struct Section {
    heading: Option<String>,
    /// Line indexes, the heading's own line included.
    start: usize,
    end: usize,
}

fn sections(lines: &[&str]) -> Vec<Section> {
    let mut sections = Vec::new();
    let mut trail: Vec<(usize, String)> = Vec::new();
    let mut start = 0;
    let mut fenced = false;

    let breadcrumb = |trail: &[(usize, String)]| {
        (!trail.is_empty()).then(|| {
            trail
                .iter()
                .map(|(_, text)| text.as_str())
                .collect::<Vec<_>>()
                .join(" › ")
        })
    };

    for (index, line) in lines.iter().enumerate() {
        if is_fence(line) {
            fenced = !fenced;
            continue;
        }

        let Some((level, text)) = heading(line).filter(|_| !fenced) else {
            continue;
        };

        if index > start {
            sections.push(Section {
                heading: breadcrumb(&trail),
                start,
                end: index,
            });
        }

        trail.retain(|(outer, _)| *outer < level);
        trail.push((level, text.to_string()));
        start = index;
    }

    if start < lines.len() {
        sections.push(Section {
            heading: breadcrumb(&trail),
            start,
            end: lines.len(),
        });
    }

    sections
}

fn clip(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUNBOOK: &str = "# Payments\n\nOwned by the payments team.\n\n## Rollback\n\nRun `deploy rollback checkout`.\nThen watch the error rate.\n\n## Scaling\n\nCheckout runs 3 replicas.\n";

    #[test]
    fn words_may_be_spread_over_a_section() {
        let hits = search_file(
            "runbooks/payments.md",
            RUNBOOK,
            &query_words("rollback error"),
        );

        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, 5);
        assert_eq!(hits[0].heading.as_deref(), Some("Payments › Rollback"));
        assert_eq!(hits[0].text, "## Rollback");
        assert_eq!(hits[0].after, None);
    }

    #[test]
    fn the_line_with_most_words_is_returned_with_its_neighbours() {
        let hits = search_file("payments.md", RUNBOOK, &query_words("checkout ERROR then"));

        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, 8);
        assert_eq!(
            hits[0].before.as_deref(),
            Some("Run `deploy rollback checkout`.")
        );
        assert_eq!(hits[0].after, None);
    }

    #[test]
    fn words_must_not_come_from_different_sections() {
        assert!(search_file("payments.md", RUNBOOK, &query_words("rollback replicas")).is_empty());
    }

    #[test]
    fn the_path_and_headings_count_as_part_of_a_section() {
        let hits = search_file(
            "runbooks/payments.md",
            RUNBOOK,
            &query_words("runbooks replicas"),
        );

        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, 12);
        assert_eq!(hits[0].heading.as_deref(), Some("Payments › Scaling"));
    }

    #[test]
    fn whole_matches_score_higher_and_code_headings_do_not_split() {
        let file = "# A\n```\n# not a heading\n```\ncheckout replicas\n";
        let hits = search_file("a.md", file, &query_words("checkout replicas"));

        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].score, 2 * 10 + 10);
        assert!(search_file("a.md", file, &[]).is_empty());
    }
}
