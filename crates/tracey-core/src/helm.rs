//! Helm template comments: `{{/* … */}}`, and with trim markers `{{- /* … */ -}}`.

use std::ops::Range;

/// Byte ranges of the Helm template comments in `source`, delimiters included.
// Go's text/template lexer rules, `lexLeftDelim` and `lexComment`: https://go.dev/src/text/template/parse/lex.go
pub(crate) fn helm_comments(source: &str) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(open) = source[from..].find("{{").map(|at| from + at) {
        match helm_comment_end(source, open) {
            Some(end) => {
                found.push(open..end);
                from = end;
            }
            None => from = open + 2,
        }
    }
    found
}

fn helm_comment_end(source: &str, open: usize) -> Option<usize> {
    let after_open = &source[open + 2..];
    let body = match after_open.strip_prefix('-') {
        Some(rest) if rest.starts_with(is_go_space) => &rest[1..],
        _ => after_open,
    };
    let inner = body.strip_prefix("/*")?;
    let close = inner.find("*/")?;
    let after_close = &inner[close + 2..];
    let closing_delimiter = if after_close.starts_with("}}") {
        "}}".len()
    } else if after_close.starts_with(is_go_space) && after_close[1..].starts_with("-}}") {
        " -}}".len()
    } else {
        return None;
    };
    Some(source.len() - after_close.len() + closing_delimiter)
}

fn is_go_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n')
}

/// Sorts comment ranges into file order and drops the part of each that lies
/// inside an earlier one, so text two comment syntaxes both enclose is read once.
pub(crate) fn in_file_order(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    ranges.sort_by_key(|range| range.start);
    let mut read_to = 0;
    let mut ordered = Vec::with_capacity(ranges.len());
    for range in ranges {
        let start = range.start.max(read_to);
        if start < range.end {
            read_to = range.end;
            ordered.push(start..range.end);
        }
    }
    ordered
}
