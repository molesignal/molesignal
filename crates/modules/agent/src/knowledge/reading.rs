// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Reading a file a window of lines at a time, so a long file can be read to its end and a line
//! that search found can be read where it is.

/// At most this much of a file goes to the model in one read.
pub const READ_BYTES: usize = 48 * 1024;
/// At most this many lines in one read.
pub const MAX_READ_LINES: usize = 2_000;

#[derive(Debug, Clone, PartialEq)]
pub struct LineWindow<'a> {
    pub text: &'a str,
    /// Counts from 1. When the window starts past the end, it is that start and `last_line` is
    /// one less.
    pub first_line: usize,
    pub last_line: usize,
    pub total_lines: usize,
    /// Where the next read starts; `None` once the window reaches the end of the file.
    pub next_offset: Option<usize>,
    /// The window is a single line longer than [`READ_BYTES`], cut short.
    pub cut: bool,
}

/// The lines from `offset` (counting from 1), at most `limit` of them and at most [`READ_BYTES`].
/// A single line longer than that is cut at a character boundary.
pub fn line_window(content: &str, offset: usize, limit: Option<usize>) -> LineWindow<'_> {
    let first_line = offset.max(1);
    let limit = limit.unwrap_or(MAX_READ_LINES).clamp(1, MAX_READ_LINES);
    let lines = content.split_inclusive('\n').collect::<Vec<_>>();
    let total_lines = lines.len();

    let start = lines
        .iter()
        .take(first_line - 1)
        .map(|line| line.len())
        .sum::<usize>();

    let mut end = start;
    let mut last_line = first_line - 1;
    let mut cut = false;

    for line in lines.iter().skip(first_line - 1).take(limit) {
        if end + line.len() > start + READ_BYTES {
            if last_line < first_line {
                end = floor_char_boundary(content, start + READ_BYTES);
                last_line = first_line;
                cut = true;
            }

            break;
        }

        end += line.len();
        last_line += 1;
    }

    LineWindow {
        text: &content[start.min(content.len())..end.min(content.len())],
        first_line,
        last_line,
        total_lines,
        next_offset: (last_line < total_lines).then_some(last_line + 1),
        cut,
    }
}

fn floor_char_boundary(text: &str, mut at: usize) -> usize {
    at = at.min(text.len());

    while !text.is_char_boundary(at) {
        at -= 1;
    }

    at
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_reads_from_its_line_and_says_where_to_go_on() {
        let content = "a\nb\nc\nd\n";

        let window = line_window(content, 2, Some(2));
        assert_eq!(window.text, "b\nc\n");
        assert_eq!((window.first_line, window.last_line), (2, 3));
        assert_eq!(window.total_lines, 4);
        assert_eq!(window.next_offset, Some(4));

        let last = line_window(content, 4, None);
        assert_eq!(last.text, "d\n");
        assert_eq!(last.next_offset, None);

        let past = line_window(content, 9, None);
        assert_eq!(past.text, "");
        assert_eq!(past.next_offset, None);
    }

    #[test]
    fn a_window_stops_at_the_byte_limit() {
        let line = format!("{}\n", "x".repeat(1_000));
        let content = line.repeat(100);

        let window = line_window(&content, 1, None);
        assert_eq!(window.last_line, READ_BYTES / line.len());
        assert_eq!(window.next_offset, Some(window.last_line + 1));
    }

    #[test]
    fn one_long_line_is_cut_at_a_character() {
        let content = "目".repeat(READ_BYTES);

        let window = line_window(&content, 1, None);
        assert!(window.text.len() <= READ_BYTES);
        assert_eq!((window.last_line, window.total_lines), (1, 1));
        assert_eq!(window.next_offset, None);
        assert!(window.cut);
    }
}
