//! Rust lexer for extracting rule references from comments
//!
//! This module implements parsing of rule references from Rust source code.
//! It scans comments for patterns like `r[verb rule.id]`.

use crate::RuleId;
use crate::parse_rule_id;
use crate::positions::ByteSpan;
#[cfg(not(feature = "reverse"))]
use crate::positions::{LineNumber, RefLocation};
use crate::positions::{ByteOffset, Comment, LineStarts};
use crate::sources::{ExtractionResult, ProjectPath, Sources};
use eyre::Result;
use facet::Facet;
use std::iter::Peekable;
use std::path::{Path, PathBuf};

/// Byte span in source code
///
/// r[impl ref.span.offset]
/// r[impl ref.span.length]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Facet)]
pub struct SourceSpan {
    /// Byte offset from start of file
    pub offset: usize,
    /// Byte length
    pub length: usize,
}

impl SourceSpan {
    pub fn new(offset: usize, length: usize) -> Self {
        Self { offset, length }
    }
}

impl From<ByteSpan> for SourceSpan {
    fn from(value: ByteSpan) -> Self {
        Self::new(value.offset().as_usize(), value.length().as_usize())
    }
}

/// The relationship type between code and a spec rule
///
/// r[impl ref.verb.impl]
/// r[impl ref.verb.verify]
/// r[impl ref.verb.depends]
/// r[impl ref.verb.related]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Facet)]
#[repr(u8)]
pub enum RefVerb {
    /// Where the requirement is defined (typically in specs/docs)
    Define,
    /// Code that fulfills/implements the requirement
    Impl,
    /// Tests that verify the implementation matches the spec
    Verify,
    /// Strict dependency - must recheck if the referenced rule changes
    Depends,
    /// Loose connection - show when reviewing
    Related,
}

impl RefVerb {
    /// Parse a verb from its string representation
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "define" => Some(RefVerb::Define),
            "impl" => Some(RefVerb::Impl),
            "verify" => Some(RefVerb::Verify),
            "depends" => Some(RefVerb::Depends),
            "related" => Some(RefVerb::Related),
            _ => None,
        }
    }

    /// Get the string representation of this verb
    pub fn as_str(&self) -> &'static str {
        match self {
            RefVerb::Define => "define",
            RefVerb::Impl => "impl",
            RefVerb::Verify => "verify",
            RefVerb::Depends => "depends",
            RefVerb::Related => "related",
        }
    }
}

impl std::fmt::Display for RefVerb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A reference to a requirement found in source code
///
/// r[impl ref.span.file]
#[derive(Debug, Clone, Facet)]
pub struct ReqReference {
    /// The prefix identifying which spec this reference belongs to
    pub prefix: String,
    /// The relationship type (impl, verify, depends, etc.)
    pub verb: RefVerb,
    /// The requirement ID (e.g., "channel.id.allocation")
    pub req_id: RuleId,
    /// File where the reference was found
    pub file: PathBuf,
    /// Line number (1-indexed)
    pub line: usize,
    /// Byte span of the reference in source
    pub span: SourceSpan,
}

/// Warning during parsing
#[derive(Debug, Clone, Facet)]
pub struct ParseWarning {
    /// File where the warning occurred
    pub file: PathBuf,
    /// Line number (1-indexed)
    pub line: usize,
    /// Byte span of the problematic text
    pub span: SourceSpan,
    /// What kind of warning
    pub kind: WarningKind,
}

/// Types of parse warnings
///
/// r[impl ref.verb.unknown]
#[derive(Debug, Clone, Facet)]
#[repr(u8)]
pub enum WarningKind {
    /// Unknown verb in `[verb rule.id]`
    UnknownVerb(String),
    /// Malformed reference
    MalformedReference,
    /// The YAML grammar could not read the file, so none of its comments were read
    UnreadableYaml,
    /// A word of a bracket in the place of a requirement ID that is no valid requirement ID
    UnreadableRequirementId(String),
}

/// Collection of requirement references extracted from source files
#[derive(Debug, Clone, Default, Facet)]
pub struct Reqs {
    /// Valid requirement references
    pub references: Vec<ReqReference>,
    /// Warnings encountered during parsing
    pub warnings: Vec<ParseWarning>,
}

impl Reqs {
    /// Create an empty Reqs collection
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of valid references
    pub fn len(&self) -> usize {
        self.references.len()
    }

    /// Whether there are no references
    pub fn is_empty(&self) -> bool {
        self.references.is_empty()
    }

    /// Extract requirements from any source
    pub fn extract(sources: impl Sources) -> Result<ExtractionResult> {
        sources.extract()
    }

    /// Extract requirements from raw content (no I/O); `path` is relative to the project root.
    pub fn extract_from_content(path: &Path, content: &str) -> Self {
        let mut reqs = Reqs::new();
        extract_from_content(path, &ProjectPath::from_relative(path), content, &mut reqs);
        reqs
    }

    /// Merge another Reqs into this one
    pub fn extend(&mut self, other: Reqs) {
        self.references.extend(other.references);
        self.warnings.extend(other.warnings);
    }
}

/// Extract requirement references from source content into the Reqs collection
///
/// When the "reverse" feature is enabled, this uses tree-sitter for proper
/// comment parsing. Otherwise, falls back to text-based scanning.
pub(crate) fn extract_from_content(
    path: &Path,
    in_project: &ProjectPath,
    content: &str,
    reqs: &mut Reqs,
) {
    #[cfg(feature = "reverse")]
    {
        // Use tree-sitter based extraction
        // r[impl ref.comments.line]
        // r[impl ref.comments.doc]
        // r[impl ref.comments.block]
        reqs.extend(Reqs::from_extracted(
            path,
            crate::code_units::refs_of_file(in_project, content),
        ));
    }

    #[cfg(not(feature = "reverse"))]
    {
        // Fallback: text-based scanning
        extract_from_content_text_based(path, in_project, content, reqs);
    }
}

#[cfg(feature = "reverse")]
impl Reqs {
    pub fn from_extracted(path: &Path, extracted: crate::code_units::ExtractedRefs) -> Self {
        let mut reqs = Reqs::new();
        for full_ref in extracted.references {
            let verb = match full_ref.verb.as_str() {
                "define" => RefVerb::Define,
                "impl" => RefVerb::Impl,
                "verify" => RefVerb::Verify,
                "depends" => RefVerb::Depends,
                "related" => RefVerb::Related,
                _ => continue,
            };
            reqs.references.push(ReqReference {
                prefix: full_ref.prefix,
                verb,
                req_id: full_ref.req_id,
                file: path.to_path_buf(),
                line: full_ref.line,
                span: SourceSpan::new(full_ref.byte_offset, full_ref.byte_length),
            });
        }
        for warning in extracted.warnings {
            reqs.warnings.push(ParseWarning {
                file: path.to_path_buf(),
                line: warning.line,
                span: SourceSpan::new(warning.byte_offset, warning.byte_length),
                kind: warning.kind,
            });
        }
        reqs
    }
}

pub(crate) fn is_valid_req_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' || c == '+'
}

#[derive(Debug)]
pub(crate) enum BracketId {
    Read(RuleId),
    Unreadable(String),
}

impl BracketId {
    /// `None` when `word` is no requirement id at all: it does not start with an ASCII letter.
    pub(crate) fn of_word(word: &str) -> Option<Self> {
        if !word.starts_with(|c: char| c.is_ascii_alphabetic()) {
            return None;
        }
        let read = word.chars().all(is_valid_req_char) && is_valid_req_id(word);
        Some(match parse_rule_id(word) {
            Some(id) if read => Self::Read(id),
            _ => Self::Unreadable(word.to_string()),
        })
    }
}

/// Reads the characters before the next whitespace or `]`; the index is that of the last one read.
pub(crate) fn bracket_word<I>(chars: &mut Peekable<I>) -> (String, Option<usize>)
where
    I: Iterator<Item = (usize, char)>,
{
    let mut word = String::new();
    let mut last_idx = None;
    while let Some(&(idx, c)) = chars.peek() {
        if c.is_whitespace() || c == ']' {
            break;
        }
        word.push(c);
        last_idx = Some(idx);
        chars.next();
    }
    (word, last_idx)
}

/// The ids after the first one in `prefix[verb id id …]`.
pub(crate) struct FurtherReqIds<I: Iterator> {
    pub(crate) ids: Vec<BracketId>,
    /// The characters after the closing `]`.
    pub(crate) rest: Peekable<I>,
    pub(crate) close_idx: usize,
}

/// Reads ` id id …]` from `chars`, which stands on the space after the first id
/// of a bracket with a verb. `None` when a word is no requirement id at all or no `]`
/// closes the bracket; `chars` is then left as it was.
pub(crate) fn further_req_ids<I>(chars: &Peekable<I>) -> Option<FurtherReqIds<I>>
where
    I: Iterator<Item = (usize, char)> + Clone,
{
    let mut ahead = chars.clone();
    let mut ids = Vec::new();
    loop {
        match ahead.next() {
            Some((_, ' ')) => {}
            Some((close_idx, ']')) if !ids.is_empty() => {
                return Some(FurtherReqIds {
                    ids,
                    rest: ahead,
                    close_idx,
                });
            }
            _ => return None,
        }
        let (word, _) = bracket_word(&mut ahead);
        ids.push(BracketId::of_word(&word)?);
    }
}

/// State for tracking ignore directives across lines.
///
/// r[impl ref.ignore.prefix]
#[cfg(not(feature = "reverse"))]
#[derive(Default)]
struct IgnoreState {
    /// Skip the next line (set by @tracey:ignore-next-line)
    ignore_next_line: Option<LineNumber>,
    /// Currently inside an ignore block (set by @tracey:ignore-start)
    /// r[impl ref.ignore.block]
    in_ignore_block: bool,
}

/// Check if a comment contains ignore directives and update state accordingly.
///
/// Returns true if the current comment's refs should be extracted (not ignored).
#[cfg(not(feature = "reverse"))]
fn check_ignore_directives(text: &str, line: LineNumber, state: &mut IgnoreState) -> bool {
    // Check for ignore directives
    // r[impl ref.ignore.next-line]
    if text.contains("@tracey:ignore-next-line") {
        state.ignore_next_line = Some(line);
        return false;
    }

    // r[impl ref.ignore.block]
    if text.contains("@tracey:ignore-start") {
        state.in_ignore_block = true;
        return false;
    }

    if text.contains("@tracey:ignore-end") {
        state.in_ignore_block = false;
        return false;
    }

    // Check if we're in an ignore block
    if state.in_ignore_block {
        return false;
    }

    // Check if previous line had ignore-next-line
    if let Some(ignore_line) = state.ignore_next_line {
        if line.is_immediately_after(ignore_line) {
            state.ignore_next_line = None;
            return false;
        }
        state.ignore_next_line = None;
    }

    true
}

/// Find the byte position where a `#` line comment starts.
///
/// Per the YAML spec a `#` opens a comment only when it is at the start of the
/// line (possibly after leading whitespace) or is immediately preceded by at
/// least one whitespace character, AND is not inside a single- or double-quoted
/// scalar.  A bare `#` embedded in a plain scalar — e.g. `url: http://x/#frag`
/// — is NOT a comment.
fn find_hash_comment_start(line: &str) -> Option<usize> {
    let mut in_single = false;
    let mut in_double = false;
    let mut prev: Option<char> = None;

    for (idx, ch) in line.char_indices() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '#' if !in_single
                && !in_double
                && (idx == 0 || prev.is_some_and(|p| p.is_whitespace())) =>
            {
                return Some(idx);
            }
            _ => {}
        }
        prev = Some(ch);
    }
    None
}

/// The `#` comments of `text`, which starts at byte `offset` of the file.
pub(crate) fn hash_comments(text: &str, offset: usize, line_starts: &LineStarts) -> Vec<Comment> {
    let mut comments = Vec::new();
    let mut line_start = offset;
    for line in text.split_inclusive('\n') {
        let line_text = line.trim_end_matches(['\n', '\r']);
        if let Some(comment_pos) = find_hash_comment_start(line_text) {
            let start = line_start + comment_pos;
            comments.push(Comment {
                bytes: start..line_start + line_text.len(),
                line: line_starts.line_number_for_offset(ByteOffset::from_usize(start)),
            });
        }
        line_start += line.len();
    }
    comments
}

#[cfg(not(feature = "reverse"))]
fn extract_from_content_text_based(
    path: &Path,
    in_project: &ProjectPath,
    content: &str,
    reqs: &mut Reqs,
) {
    // Track line starts for computing line numbers from byte offsets
    let line_starts = LineStarts::from_content(content);

    // Pre-compute file-level code mask for doc-comment groups so that fenced
    // code blocks spanning multiple `///` / `//!` lines are properly masked.
    let file_code_mask = crate::markdown::compute_doc_comment_code_mask(content);

    let mut ignore_state = IgnoreState::default();

    let is_hash_file = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e, "yml" | "yaml"))
        || crate::languages::is_hash_comment_file(path);

    let listed_comments = match crate::helm::HelmTemplate::parse(in_project, content) {
        Some(template) => {
            let mut comments = template.comments;
            for yaml in &template.yaml {
                let text = &content[yaml.start_byte..yaml.end_byte];
                comments.extend(hash_comments(text, yaml.start_byte, &line_starts));
            }
            comments.sort_by_key(|comment| comment.bytes.start);
            Some(comments)
        }
        // These files use # as their only comment syntax; skip // and /* */ scanning
        // entirely to avoid false positives (e.g. URLs containing //).
        None if is_hash_file => Some(hash_comments(content, 0, &line_starts)),
        None => None,
    };
    if let Some(comments) = listed_comments {
        for comment in comments {
            let text = &content[comment.bytes.clone()];
            if check_ignore_directives(text, comment.line, &mut ignore_state) {
                extract_references_from_text(
                    path,
                    text,
                    ByteOffset::from_usize(comment.bytes.start),
                    comment.line,
                    &file_code_mask,
                    reqs,
                );
            }
        }
        return;
    }

    // Scan for comments and extract references
    for (line_idx, line) in content.lines().enumerate() {
        let line_num = LineNumber::from_zero_based(line_idx);
        let line_start = line_starts.line_start_for_index(line_idx);

        // Check for line comments (// or ///)
        if let Some(comment_pos) = line.find("//") {
            let comment = &line[comment_pos..];
            let comment_start = line_start.add(comment_pos);

            if check_ignore_directives(comment, line_num, &mut ignore_state) {
                extract_references_from_text(
                    path,
                    comment,
                    comment_start,
                    line_num,
                    &file_code_mask,
                    reqs,
                );
            }
        }
    }

    // Handle block comments /* */ — not applicable to YAML.
    {
        let mut in_block_comment = false;
        let mut block_start = 0;
        let mut block_line = LineNumber::from_one_based(1);
        let mut i = 0;
        let bytes = content.as_bytes();

        while i < bytes.len() {
            if in_block_comment {
                if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    let block_content = &content[block_start..i];
                    if check_ignore_directives(block_content, block_line, &mut ignore_state) {
                        extract_references_from_text(
                            path,
                            block_content,
                            ByteOffset::from_usize(block_start),
                            block_line,
                            &file_code_mask,
                            reqs,
                        );
                    }
                    in_block_comment = false;
                    i += 2;
                    continue;
                }
            } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                in_block_comment = true;
                block_start = i + 2;
                block_line = line_starts.line_number_for_offset(ByteOffset::from_usize(i));
                i += 2;
                continue;
            }
            i += 1;
        }
    }
}

/// Extract rule references from a piece of text (comment content)
#[cfg(not(feature = "reverse"))]
fn extract_references_from_text(
    path: &Path,
    text: &str,
    text_offset: ByteOffset,
    base_line: LineNumber,
    file_code_mask: &[bool],
    reqs: &mut Reqs,
) {
    let code_mask = crate::markdown::markdown_code_mask(text);
    let mut chars = text.char_indices().peekable();
    let mut prev_ch: Option<char> = None;

    while let Some((start_idx, ch)) = chars.next() {
        // Check both per-text mask and file-level mask for doc-comment groups
        let file_idx = text_offset.as_usize() + start_idx;
        if crate::markdown::is_code_index(start_idx, &code_mask)
            || crate::markdown::is_code_index(file_idx, file_code_mask)
        {
            prev_ch = Some(ch);
            continue;
        }
        // r[impl ref.syntax.brackets+2]
        // r[impl ref.prefix.matching+3]
        // Match any valid prefix (alphanumeric) followed by '['
        // Only start a prefix scan when NOT preceded by a word character,
        // so that identifiers like `slot_count[i]` are not misinterpreted.
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            if prev_ch.is_some_and(|pc| pc.is_ascii_alphanumeric() || pc == '_') {
                prev_ch = Some(ch);
                continue;
            }
            let prefix_start = start_idx;
            let mut prefix = String::new();
            prefix.push(ch);

            // Continue reading prefix (can be multi-char like "h2")
            while let Some(&(_, next_ch)) = chars.peek() {
                if next_ch == '[' {
                    break; // Found the bracket
                } else if next_ch.is_ascii_lowercase() || next_ch.is_ascii_digit() {
                    prefix.push(next_ch);
                    chars.next();
                } else {
                    break; // Not a valid prefix character
                }
            }

            // Check if we have '[' after the prefix
            if let Some(&(_bracket_idx, next_ch)) = chars.peek() {
                if next_ch != '[' {
                    continue; // Not an annotation
                }
                chars.next(); // consume '['
            } else {
                continue;
            }

            // Try to parse: r[verb rule.id] or r[rule.id]
            let mut first_word = String::new();
            let mut valid = true;

            // First char must be an ASCII letter. Case is preserved: lowercase
            // first words are still tried as a verb (the only verbs are lowercase);
            // uppercase or mixed-case first words flow through as a rule-ID body.
            if let Some(&(_, first_char)) = chars.peek() {
                if first_char.is_ascii_alphabetic() {
                    first_word.push(first_char);
                    chars.next();
                } else {
                    valid = false;
                }
            } else {
                valid = false;
            }

            if valid {
                // Read the first word (could be verb or start of rule ID)
                // r[impl ref.syntax.req-id]
                while let Some(&(_, c)) = chars.peek() {
                    if c == ']' || c == ' ' {
                        break;
                    } else if is_valid_req_char(c) {
                        first_word.push(c);
                        chars.next();
                    } else {
                        valid = false;
                        break;
                    }
                }
            }

            if !valid || first_word.is_empty() {
                continue;
            }

            // Check what follows
            if let Some(&(end_idx, next_char)) = chars.peek() {
                if next_char == ' ' {
                    // Space after first word - might be r[verb rule.id]
                    // r[impl ref.syntax.verb]
                    if let Some(verb) = RefVerb::parse(&first_word) {
                        chars.next(); // consume space

                        // First char of rule ID must be an ASCII letter.
                        // Case is preserved (StrictDoc-style UIDs like BR-001).
                        let (word, last_idx) = bracket_word(&mut chars);
                        let Some(first) = BracketId::of_word(&word) else {
                            continue;
                        };
                        let mut final_idx = last_idx.unwrap_or(end_idx);
                        let mut ids = vec![first];
                        match chars.peek().copied() {
                            Some((idx, ']')) => {
                                chars.next();
                                final_idx = idx;
                            }
                            Some((idx, ' ')) => {
                                final_idx = idx;
                                if let Some(further) = further_req_ids(&chars) {
                                    chars = further.rest;
                                    final_idx = further.close_idx;
                                    ids.extend(further.ids);
                                }
                            }
                            Some((idx, _)) => final_idx = idx,
                            None => {}
                        }

                        let location = RefLocation::from_relative_indices(
                            base_line,
                            text_offset,
                            prefix_start,
                            final_idx,
                        );
                        for id in ids {
                            push_bracket_id(reqs, path, &prefix, verb, location, id);
                        }
                    } else {
                        // Not a known verb - just ignore it. We only match rule
                        // references with known verbs: impl, verify, define, depends, related
                        // This avoids false positives on things like [payload bytes]
                    }
                } else if next_char == ']' {
                    // Immediate close - this is r[rule.id] format (defaults to impl)
                    // r[impl ref.verb.default]
                    chars.next(); // consume ]

                    if let Some(id) = BracketId::of_word(&first_word) {
                        let location = RefLocation::from_relative_indices(
                            base_line,
                            text_offset,
                            prefix_start,
                            end_idx,
                        );
                        push_bracket_id(reqs, path, &prefix, RefVerb::Impl, location, id);
                    }
                }
            }
            // After parsing (successful or not), the last consumed char is
            // somewhere inside the bracket expression. Set prev_ch to ']'
            // as a safe non-word character so that a legitimate reference
            // immediately following is not skipped.
            prev_ch = Some(']');
        } else {
            prev_ch = Some(ch);
        }
    }

    extract_relation_annotations(path, text, text_offset, base_line, file_code_mask, reqs);
}

#[cfg(not(feature = "reverse"))]
fn push_bracket_id(
    reqs: &mut Reqs,
    path: &Path,
    prefix: &str,
    verb: RefVerb,
    location: RefLocation,
    id: BracketId,
) {
    match id {
        BracketId::Read(req_id) => reqs.references.push(ReqReference {
            prefix: prefix.to_string(),
            verb,
            req_id,
            file: path.to_path_buf(),
            line: location.line().as_usize(),
            span: location.span().into(),
        }),
        BracketId::Unreadable(text) => reqs.warnings.push(ParseWarning {
            file: path.to_path_buf(),
            line: location.line().as_usize(),
            span: location.span().into(),
            kind: WarningKind::UnreadableRequirementId(text),
        }),
    }
}

/// Scan `text` for StrictDoc-style `@relation(...)` annotations and emit a
/// [`ReqReference`] for each UID.
///
/// Multi-UID annotations expand to one reference per UID, all sharing the call's span.
/// See [`crate::relation::relation_markers`] for how roles and scopes map to verbs;
/// malformed markers and unmapped roles emit a parse warning.
#[cfg(not(feature = "reverse"))]
fn extract_relation_annotations(
    path: &Path,
    text: &str,
    text_offset: ByteOffset,
    base_line: LineNumber,
    file_code_mask: &[bool],
    reqs: &mut Reqs,
) {
    use crate::relation::{RelationMarker, RelationVerb, relation_markers};

    let code_mask = crate::markdown::markdown_code_mask(text);
    for marker in relation_markers(text) {
        // Honour code-mask: ignore `@relation` inside inline code spans or
        // fenced code blocks, same as `r[...]` markers.
        let start = marker.start();
        if crate::markdown::is_code_index(start, &code_mask)
            || crate::markdown::is_code_index(text_offset.as_usize() + start, file_code_mask)
        {
            continue;
        }
        let (start, end, verb, uids) = match marker {
            RelationMarker::Warning { start, end } => {
                let location = RefLocation::from_relative_indices(
                    base_line,
                    text_offset,
                    start,
                    end.saturating_sub(1),
                );
                reqs.warnings.push(ParseWarning {
                    file: path.to_path_buf(),
                    line: location.line().as_usize(),
                    span: location.span().into(),
                    kind: WarningKind::MalformedReference,
                });
                continue;
            }
            RelationMarker::Refs {
                start,
                end,
                verb,
                uids,
            } => (start, end, verb, uids),
        };
        let verb = match verb {
            RelationVerb::Impl => RefVerb::Impl,
            RelationVerb::Verify => RefVerb::Verify,
        };

        let location = RefLocation::from_relative_indices(
            base_line,
            text_offset,
            start,
            end.saturating_sub(1),
        );

        for uid in &uids {
            if let Some(rule_id) = parse_rule_id(uid) {
                reqs.references.push(ReqReference {
                    prefix: "r".to_string(),
                    verb,
                    req_id: rule_id,
                    file: path.to_path_buf(),
                    line: location.line().as_usize(),
                    span: location.span().into(),
                });
            } else {
                reqs.warnings.push(ParseWarning {
                    file: path.to_path_buf(),
                    line: location.line().as_usize(),
                    span: location.span().into(),
                    kind: WarningKind::MalformedReference,
                });
            }
        }
    }
}

// r[impl ref.syntax.req-id+3]
pub(crate) fn is_valid_req_id(req_id: &str) -> bool {
    let Some(parsed) = parse_rule_id(req_id) else {
        return false;
    };
    !parsed.base.ends_with('.')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_simple_reference_legacy() {
        let content = r#"
            // See r[channel.id.allocation] for details
            fn allocate_id() {}
        "#;

        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs.references[0].prefix, "r");
        assert_eq!(reqs.references[0].req_id, "channel.id.allocation");
        assert_eq!(reqs.references[0].verb, RefVerb::Impl);
    }

    // r[verify ref.syntax.req-id+3]
    #[test]
    fn test_extract_all_valid_req_chars() {
        let content = r#"
            // See r[channel0_config.no-reuse] for details
            fn set_channel0_config() {}
        "#;

        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs.references[0].prefix, "r");
        assert_eq!(reqs.references[0].req_id, "channel0_config.no-reuse");
        assert_eq!(reqs.references[0].verb, RefVerb::Impl);
    }

    #[test]
    fn test_extract_with_explicit_verb() {
        let content = r#"
            // r[impl channel.id.allocation]
            fn allocate_id() {}

            // r[verify channel.id.parity]
            #[test]
            fn test_parity() {}

            // r[depends channel.framing]
            fn needs_framing() {}

            // r[related channel.errors]
            fn handle_errors() {}

            // r[define channel.id.format]
            // This is where we define the format
        "#;

        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(reqs.len(), 5);

        assert_eq!(reqs.references[0].verb, RefVerb::Impl);
        assert_eq!(reqs.references[0].req_id, "channel.id.allocation");

        assert_eq!(reqs.references[1].verb, RefVerb::Verify);
        assert_eq!(reqs.references[1].req_id, "channel.id.parity");

        assert_eq!(reqs.references[2].verb, RefVerb::Depends);
        assert_eq!(reqs.references[2].req_id, "channel.framing");

        assert_eq!(reqs.references[3].verb, RefVerb::Related);
        assert_eq!(reqs.references[3].req_id, "channel.errors");

        assert_eq!(reqs.references[4].verb, RefVerb::Define);
        assert_eq!(reqs.references[4].req_id, "channel.id.format");
    }

    #[test]
    fn test_extract_multiple_references() {
        let content = r#"
            /// Implements r[channel.id.parity] and r[channel.id.no-reuse]
            fn next_channel_id() {}
        "#;

        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs.references[0].req_id, "channel.id.parity");
        assert_eq!(reqs.references[1].req_id, "channel.id.no-reuse");
    }

    #[test]
    fn test_mixed_syntax() {
        let content = r#"
            // Short form: r[channel.id.one] and explicit: r[verify channel.id.two]
            fn foo() {}
        "#;

        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs.references[0].req_id, "channel.id.one");
        assert_eq!(reqs.references[0].verb, RefVerb::Impl);
        assert_eq!(reqs.references[1].req_id, "channel.id.two");
        assert_eq!(reqs.references[1].verb, RefVerb::Verify);
    }

    #[test]
    fn test_extract_versioned_references() {
        let content = r#"
            // r[impl auth.login+2]
            // r[verify auth.session+3]
            fn foo() {}
        "#;

        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs.references[0].req_id, "auth.login+2");
        assert_eq!(reqs.references[1].req_id, "auth.session+3");
    }

    #[test]
    fn test_extract_single_segment_references() {
        let content = r#"
            // r[impl link]
            // r[link]
            fn foo() {}
        "#;

        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs.references[0].req_id, "link");
        assert_eq!(reqs.references[1].req_id, "link");
    }

    #[test]
    fn test_reject_invalid_version_suffix() {
        let content = r#"
            // r[impl auth.login+]
            // r[impl auth.session+0]
            fn foo() {}
        "#;

        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(reqs.len(), 0);
    }

    #[test]
    fn test_warn_on_rejected_reference() {
        let content = r#"
            // r[impl link.]
            // r[link.]
            fn foo() {}
        "#;

        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(reqs.len(), 0);
        assert_eq!(reqs.warnings.len(), 2);
        assert!(
            reqs.warnings
                .iter()
                .all(|warning| matches!(&warning.kind, WarningKind::UnreadableRequirementId(text) if text == "link."))
        );
    }

    #[test]
    fn test_ignore_non_rule_brackets() {
        let content = r#"
            // array[0] is not a rule
            // [Some text] is not a rule either
            fn foo() {}
        "#;

        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(reqs.len(), 0);
    }

    #[test]
    fn test_unknown_verb_ignored() {
        // Unknown verbs are silently ignored to avoid false positives
        // on things like [payload bytes] in documentation
        let content = r#"
            // [frobnicate rule.id]
            // [payload bytes]
            fn foo() {}
        "#;

        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(reqs.len(), 0);
        assert_eq!(reqs.warnings.len(), 0); // No warnings for unknown verbs
    }

    #[test]
    fn test_verb_display() {
        assert_eq!(RefVerb::Impl.to_string(), "impl");
        assert_eq!(RefVerb::Verify.to_string(), "verify");
        assert_eq!(RefVerb::Depends.to_string(), "depends");
        assert_eq!(RefVerb::Related.to_string(), "related");
        assert_eq!(RefVerb::Define.to_string(), "define");
    }

    #[test]
    fn test_span_tracking() {
        let content = "// r[impl foo.bar]";
        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs.references[0].prefix, "r");
        assert_eq!(reqs.references[0].span.offset, 3); // after "// ", points to 'r'
    }

    #[test]
    fn test_span_length_includes_closing_bracket() {
        let content = "// r[foo.bar]";
        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs.references[0].span.length, "r[foo.bar]".len());
    }

    #[test]
    fn test_multi_char_prefix() {
        let content = r#"
            // h2[impl stream.priority]
            // m[verify message.format]
            fn test() {}
        "#;

        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs.references[0].prefix, "h2");
        assert_eq!(reqs.references[0].req_id, "stream.priority");
        assert_eq!(reqs.references[1].prefix, "m");
        assert_eq!(reqs.references[1].req_id, "message.format");
    }

    #[test]
    fn test_jsx_block_comments() {
        let content = r#"
            return html`
              ${/* r[impl dashboard.header.search] */ null}
              <input type="text" />
            `;
        "#;

        let reqs = Reqs::extract_from_content(Path::new("test.tsx"), content);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs.references[0].prefix, "r");
        assert_eq!(reqs.references[0].verb, RefVerb::Impl);
        assert_eq!(reqs.references[0].req_id, "dashboard.header.search");
    }

    #[test]
    fn test_ignore_refs_inside_inline_backticks_in_comments() {
        let content = r#"
            // See `r[impl ignored.inline]` for docs
            // r[impl visible.ref]
            fn test() {}
        "#;

        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs.references[0].req_id, "visible.ref");
    }

    #[test]
    fn test_ignore_refs_inside_fenced_code_in_comments() {
        let content = r#"
            /*
            ```markdown
            r[impl ignored.fenced]
            ```
            r[impl visible.ref]
            */
            fn test() {}
        "#;

        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs.references[0].req_id, "visible.ref");
    }

    #[test]
    fn test_fenced_code_in_inner_doc_comments() {
        let content = "//! ```text\n//! slot_count[i]\n//! ```\n";
        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(
            reqs.len(),
            0,
            "fenced code in //! should produce no annotations"
        );
        assert_eq!(reqs.warnings.len(), 0);
    }

    #[test]
    fn test_fenced_code_in_outer_doc_comments() {
        let content = "/// ```rust\n/// // r[haha.hehe]\n/// ```\n";
        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(
            reqs.len(),
            0,
            "fenced code in /// should produce no annotations"
        );
        assert_eq!(reqs.warnings.len(), 0);
    }

    #[test]
    fn test_identifier_before_bracket_not_annotation() {
        let content = "/// slot_count[i] is fun\n";
        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(reqs.len(), 0, "identifier[x] should not be an annotation");
        assert_eq!(reqs.warnings.len(), 0);
    }

    #[test]
    fn test_inline_backtick_in_doc_comment() {
        let content = "/// `r[haha.hehe]` yey\n";
        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(
            reqs.len(),
            0,
            "inline code in /// should produce no annotations"
        );
    }

    #[test]
    fn test_legitimate_ref_after_whitespace_still_works() {
        let content = "/// r[impl foo.bar]\n";
        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs.references[0].prefix, "r");
        assert_eq!(reqs.references[0].verb, RefVerb::Impl);
        assert_eq!(reqs.references[0].req_id, "foo.bar");
    }

    #[test]
    fn test_uppercase_rule_id_in_marker_is_preserved() {
        let content = "// r[impl BR-001]\nfn f() {}\n";
        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs.references[0].req_id, "BR-001");
        assert_eq!(reqs.references[0].verb, RefVerb::Impl);
    }

    #[test]
    fn test_mixed_case_rule_id_in_marker_is_preserved() {
        let content = "// r[verify Auth.Login]\nfn f() {}\n";
        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs.references[0].req_id, "Auth.Login");
        assert_eq!(reqs.references[0].verb, RefVerb::Verify);
    }

    #[test]
    fn test_uppercase_rule_id_no_verb_defaults_to_impl() {
        let content = "// r[BR-001]\nfn f() {}\n";
        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs.references[0].req_id, "BR-001");
        assert_eq!(reqs.references[0].verb, RefVerb::Impl);
    }

    #[test]
    fn test_relation_annotation_single_uid() {
        let content = "// @relation(BR-001, scope=function)\nfn f() {}\n";
        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs.references[0].req_id, "BR-001");
        assert_eq!(reqs.references[0].verb, RefVerb::Impl);
        assert_eq!(reqs.references[0].prefix, "r");
    }

    #[test]
    fn test_relation_annotation_role_verifies() {
        let content = "// @relation(BR-001, role=Verifies)\nfn f() {}\n";
        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs.references[0].verb, RefVerb::Verify);
    }

    #[test]
    fn test_relation_annotation_multi_uid_shares_span() {
        let content = "// @relation(BR-001, BR-002, scope=function, role=Verifies)\nfn f() {}\n";
        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs.references[0].req_id, "BR-001");
        assert_eq!(reqs.references[1].req_id, "BR-002");
        assert_eq!(reqs.references[0].verb, RefVerb::Verify);
        assert_eq!(reqs.references[1].verb, RefVerb::Verify);
        // Both annotations share the same span (the @relation call)
        assert_eq!(
            reqs.references[0].span.offset,
            reqs.references[1].span.offset
        );
        assert_eq!(
            reqs.references[0].span.length,
            reqs.references[1].span.length
        );
    }

    #[test]
    fn test_relation_annotation_refines_warns_and_skips() {
        let content = "// @relation(BR-001, role=Refines)\nfn f() {}\n";
        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(reqs.len(), 0, "Refines role must not produce a reference");
        assert_eq!(reqs.warnings.len(), 1);
        assert!(matches!(
            reqs.warnings[0].kind,
            WarningKind::MalformedReference
        ));
    }

    #[test]
    fn test_fixture_strictdoc_lib_rs_yields_all_refs() {
        // Mirror of the integration fixture so any drift in lexer is caught here.
        let content = "// Implementation site: @relation, no explicit role -> Implements.
// @relation(BR-001, scope=function)
pub fn connect() {}

// Test site: explicit Verifies role.
// @relation(BR-002, scope=function, role=Verifies)
#[test]
fn test_heartbeat_emitted() {}

// Multi-UID annotation; both UIDs share the same span.
// @relation(BR-001, BR-002, scope=function, role=Verifies)
fn dual_verify() {}

// Refines role is rejected for v1: warning, no reference produced.
// @relation(BR-003, role=Refines)
fn refines_placeholder() {}

// Legacy r[...] marker uses the same prefix and continues to work alongside @relation.
// r[impl BR-003]
pub fn reconnect() {}
";
        let reqs = Reqs::extract_from_content(Path::new("src/lib.rs"), content);
        let ids: Vec<String> = reqs
            .references
            .iter()
            .map(|r| format!("{:?} {}", r.verb, r.req_id))
            .collect();
        // 1 impl BR-001 + 1 verify BR-002 + 2 verify (BR-001, BR-002) + 1 impl BR-003 = 5 refs
        assert_eq!(reqs.len(), 5, "expected 5 references, got: {ids:?}");
        // Refines produces a warning
        assert_eq!(reqs.warnings.len(), 1);
    }

    #[test]
    fn test_yaml_only_scans_hash_comments() {
        // URLs with // must not produce false positives in YAML files.
        let content = "url: https://example.com/api\n# r[impl yaml.endpoint]\npath: /v1\n";
        let reqs = Reqs::extract_from_content(Path::new("config.yaml"), content);
        assert_eq!(reqs.len(), 1, "only the # comment should be extracted");
        assert_eq!(reqs.references[0].req_id, "yaml.endpoint");
    }

    // r[verify ref.parser.hash-files]
    #[test]
    fn test_hash_files_read_hash_comments_by_name_and_extension() {
        let content = "FROM scratch\n# r[impl delivery.deploy.non-root+1]\nUSER 65532\n";
        for name in [
            "Dockerfile",
            "Containerfile",
            "Dockerfile.prod",
            "Containerfile.dev",
            "app.dockerfile",
            "app.containerfile",
            "sub/Dockerfile",
        ] {
            let reqs = Reqs::extract_from_content(Path::new(name), content);
            assert_eq!(
                named(&reqs),
                [(RefVerb::Impl, "delivery.deploy.non-root", 1)],
                "{name}"
            );
        }
        let nginx = "add_header X-Frame-Options DENY; # r[impl delivery.headers+1]\n";
        let reqs = Reqs::extract_from_content(Path::new("security-headers.conf"), nginx);
        assert_eq!(named(&reqs), [(RefVerb::Impl, "delivery.headers", 1)]);
    }

    // r[verify ref.parser.hash-files]
    #[test]
    fn test_hash_files_ignore_slash_comments_and_other_names() {
        let slashes = "// r[impl a.slashes+1]\n/* r[impl a.block+1] */\n";
        for name in ["Dockerfile", "x.conf", "Dockerfile.dev"] {
            let reqs = Reqs::extract_from_content(Path::new(name), slashes);
            assert_eq!(reqs.len(), 0, "{name}");
        }
        for name in ["Dockerfiles", "MyDockerfile", "notes.xyz", "Dockerfile_prod"] {
            assert!(!crate::is_supported_file(Path::new(name)), "{name}");
        }
        for name in ["Dockerfile", "Containerfile.dev", "x.conf", "a.rs"] {
            assert!(crate::is_supported_file(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn test_yaml_block_comment_syntax_not_scanned() {
        // /* */ is not valid YAML comment syntax; must not be parsed as one.
        let content = "/* r[impl yaml.false-positive] */\n";
        let reqs = Reqs::extract_from_content(Path::new("config.yml"), content);
        assert_eq!(
            reqs.len(),
            0,
            "/* */ should not be treated as a comment in YAML"
        );
    }

    #[test]
    fn test_yaml_hash_in_scalar_not_parsed() {
        // '#' embedded in a plain scalar (no preceding whitespace) is not a comment.
        let content = "url: https://example.com/#frag r[impl should.not.parse]\n";
        let reqs = Reqs::extract_from_content(Path::new("config.yaml"), content);
        assert_eq!(
            reqs.len(),
            0,
            "# inside a scalar value must not be treated as a comment"
        );
    }

    #[test]
    fn test_yaml_hash_after_space_is_comment() {
        // '#' preceded by whitespace is a valid YAML comment.
        let content = "key: value # r[impl yaml.inline]\n";
        let reqs = Reqs::extract_from_content(Path::new("config.yaml"), content);
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs.references[0].req_id, "yaml.inline");
    }

    fn named(reqs: &Reqs) -> Vec<(RefVerb, &str, u32)> {
        reqs.references
            .iter()
            .map(|r| (r.verb, r.req_id.base.as_str(), r.req_id.version))
            .collect()
    }

    #[test]
    fn test_bracket_with_verb_and_several_ids_names_each() {
        for verb in [
            RefVerb::Impl,
            RefVerb::Verify,
            RefVerb::Depends,
            RefVerb::Related,
        ] {
            let content = format!("// r[{verb} a.one+2 b.two+1]\nfn f() {{}}\n");
            let reqs = Reqs::extract_from_content(Path::new("test.rs"), &content);
            assert_eq!(
                named(&reqs),
                [(verb, "a.one", 2), (verb, "b.two", 1)],
                "{content}"
            );
        }
    }

    #[test]
    fn test_helm_template_comments_are_read_in_yaml() {
        let content = "{{/* r[impl c.helm+1] */}}\n{{- /* r[impl c.trimmed+1] */ -}}\n# r[impl f.yamlhash+1]\nkind: Deployment\n";
        for file in ["templates/deploy.yaml", "templates/deploy.yml"] {
            let reqs = Reqs::extract_from_content(Path::new(file), content);
            assert_eq!(
                named(&reqs),
                [
                    (RefVerb::Impl, "c.helm", 1),
                    (RefVerb::Impl, "c.trimmed", 1),
                    (RefVerb::Impl, "f.yamlhash", 1),
                ],
                "{file}"
            );
        }
    }

    #[test]
    fn test_tpl_files_are_read_with_helm_template_comments() {
        assert!(crate::is_supported_extension(std::ffi::OsStr::new("tpl")));
        let content = "{{/* r[impl d.tpl+1] */}}\n{{- define \"app.name\" -}}\napp\n{{- end -}}\n";
        let reqs = Reqs::extract_from_content(Path::new("_helpers.tpl"), content);
        assert_eq!(named(&reqs), [(RefVerb::Impl, "d.tpl", 1)]);
    }

    #[test]
    fn test_helm_template_gives_every_reference_at_its_line() {
        let lines = [
            "{{/* r[impl h.template-comment+1] */}}",
            "apiVersion: apps/v1",
            "metadata:",
            "  name: {{ include \"app.name\" . }}",
            "  # r[impl h.hash-between-actions+1]",
            "spec:",
            "  replicas: {{ .Values.replicas }} # r[impl h.hash-after-action+1]",
            "{{- /* r[impl h.trimmed-comment+1] */ -}}",
            "  template:",
            "    {{- if .Values.enabled }}",
            "    # r[impl h.hash-in-if+1]",
            "    {{- end }}",
        ];
        let content = lines.join("\n") + "\n";
        let reqs =
            Reqs::extract_from_content(Path::new("chart/templates/deployment.yaml"), &content);
        let found: Vec<(&str, usize)> = reqs
            .references
            .iter()
            .map(|r| (r.req_id.base.as_str(), r.line))
            .collect();
        assert_eq!(
            found,
            [
                ("h.template-comment", 1),
                ("h.hash-between-actions", 5),
                ("h.hash-after-action", 7),
                ("h.trimmed-comment", 8),
                ("h.hash-in-if", 11),
            ]
        );
    }

    #[test]
    fn test_yaml_under_no_templates_folder_is_read_as_plain_yaml() {
        let content =
            "# r[impl p.hash+1]\nkey: value\nnote: \"{{/* r[impl p.template-comment+1] */}}\"\n";
        let reqs = Reqs::extract_from_content(Path::new("config/settings.yaml"), content);
        assert_eq!(named(&reqs), [(RefVerb::Impl, "p.hash", 1)]);
    }

    #[cfg(feature = "reverse")]
    #[test]
    fn test_plain_yaml_the_grammar_rejects_gives_a_warning_and_no_reference() {
        let content = "# r[impl p.hash+1]\nkey: value\n{{/* r[impl p.template-comment+1] */}}\n";
        let file = Path::new("config/settings.yaml");
        let reqs = Reqs::extract_from_content(file, content);
        assert_eq!(named(&reqs), []);
        let warnings: Vec<(&Path, &WarningKind)> = reqs
            .warnings
            .iter()
            .map(|warning| (warning.file.as_path(), &warning.kind))
            .collect();
        assert!(
            matches!(warnings.as_slice(), [(warned, WarningKind::UnreadableYaml)] if *warned == file),
            "{warnings:?}"
        );
    }

    #[test]
    fn test_bracket_whose_second_word_is_no_req_id_is_read_as_before() {
        let content = "// r[impl a.one+2 2nd-word]\nfn f() {}\n";
        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        // The tree-sitter build drops such a bracket; the text build reads its first id.
        #[cfg(feature = "reverse")]
        let expected: [(RefVerb, &str, u32); 0] = [];
        #[cfg(not(feature = "reverse"))]
        let expected = [(RefVerb::Impl, "a.one", 2)];
        assert_eq!(named(&reqs), expected);
        assert_eq!(reqs.warnings.len(), 0);
    }

    fn unreadable_ids(reqs: &Reqs) -> Vec<(usize, &str)> {
        reqs.warnings
            .iter()
            .map(|warning| match &warning.kind {
                WarningKind::UnreadableRequirementId(text) => (warning.line, text.as_str()),
                other => panic!("unexpected warning {other:?}"),
            })
            .collect()
    }

    #[test]
    fn test_bracket_with_an_unreadable_id_names_nothing_and_warns_of_the_id() {
        let content = "// r[impl Bad!Id+1]\n// r[impl a.b+x]\nfn f() {}\n";
        let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
        assert_eq!(named(&reqs), []);
        assert_eq!(unreadable_ids(&reqs), [(1, "Bad!Id+1"), (2, "a.b+x")]);
    }

    #[test]
    fn test_bracket_with_an_unreadable_id_beside_a_readable_one_names_the_readable_one() {
        for content in [
            "// r[verify a.one+2 Bad!Id+1]\nfn f() {}\n",
            "// r[verify Bad!Id+1 a.one+2]\nfn f() {}\n",
        ] {
            let reqs = Reqs::extract_from_content(Path::new("test.rs"), content);
            assert_eq!(named(&reqs), [(RefVerb::Verify, "a.one", 2)], "{content}");
            assert_eq!(unreadable_ids(&reqs), [(1, "Bad!Id+1")], "{content}");
        }
    }

    #[test]
    fn test_yaml_hash_in_quoted_scalar_not_parsed() {
        // '#' inside a quoted string is not a comment.
        let content = "msg: \"hello # r[impl yaml.false-positive]\"\n";
        let reqs = Reqs::extract_from_content(Path::new("config.yaml"), content);
        assert_eq!(
            reqs.len(),
            0,
            "# inside a double-quoted scalar must not be a comment"
        );
    }
}
