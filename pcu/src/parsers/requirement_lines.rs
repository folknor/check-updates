//! Shared preprocessing for pip requirements manifests and lock files.

use std::ops::Range;

/// One logical requirement line: physical line-continuations (`\` at end of
/// line) joined into a single string, tagged with the 1-indexed line number the
/// logical line *started* on.
pub(super) struct LogicalLine {
    pub(super) line_number: usize,
    pub(super) text: String,
    segments: Vec<(Range<usize>, usize)>,
}

impl LogicalLine {
    pub(super) fn declaration_span(&self) -> Option<Range<usize>> {
        let (segment, offset) = self
            .segments
            .iter()
            .find(|(segment, _)| !segment.is_empty())?;
        Some(*offset..*offset + segment.len())
    }

    /// Map a specifier contained in one original physical line.
    /// A split specifier contains synthetic whitespace at the join. Replacing
    /// that range as a single span would discard the continuation and its
    /// formatting, so it retains declaration identity only.
    pub(super) fn source_span(&self, span: Range<usize>) -> Option<Range<usize>> {
        let (segment, offset) = self
            .segments
            .iter()
            .find(|(segment, _)| segment.start <= span.start && span.end <= segment.end)?;
        Some(offset + (span.start - segment.start)..offset + (span.end - segment.start))
    }
}

/// Join physical lines ending in `\` into logical lines.
pub(super) fn logical_lines(content: &str) -> Vec<LogicalLine> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut start = 0usize;

    let mut segments = Vec::new();
    let mut offset = 0;
    for (idx, physical) in content.split_inclusive('\n').enumerate() {
        if buf.is_empty() {
            start = idx + 1;
        }

        let trimmed = physical.trim_end();
        let head = trimmed.strip_suffix('\\');
        let segment = head.unwrap_or(trimmed);
        segments.push((buf.len()..buf.len() + segment.len(), offset));
        buf.push_str(segment);
        offset += physical.len();
        if head.is_some() {
            buf.push(' ');
        } else {
            out.push(LogicalLine {
                line_number: start,
                text: std::mem::take(&mut buf),
                segments: std::mem::take(&mut segments),
            });
        }
    }

    if !buf.is_empty() {
        out.push(LogicalLine {
            line_number: start,
            text: buf,
            segments,
        });
    }

    out
}

/// Strip an inline comment.
///
/// PEP 508 requires whitespace before a `#` for it to start a comment, and pip
/// follows the same rule. Cutting at the first `#` anywhere truncates the
/// `#egg=` and `#sha256=` fragments that are a legitimate part of a URL.
pub(super) fn strip_comment(line: &str) -> &str {
    if line.trim_start().starts_with('#') {
        return "";
    }

    let bytes = line.as_bytes();
    for (i, b) in bytes.iter().enumerate() {
        if *b == b'#' && i > 0 && (bytes[i - 1] == b' ' || bytes[i - 1] == b'\t') {
            return &line[..i];
        }
    }

    line
}

/// Remove pip's per-requirement hash options before parsing the requirement.
pub(super) fn strip_hashes(line: &str) -> String {
    let mut tokens = line.split_whitespace();
    let mut requirement = Vec::new();
    while let Some(token) = tokens.next() {
        if token == "--hash" {
            tokens.next();
        } else if !token.starts_with("--hash=") {
            requirement.push(token);
        }
    }
    requirement.join(" ")
}
