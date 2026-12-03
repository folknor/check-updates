//! Shared preprocessing for pip requirements manifests and lock files.

/// One logical requirement line: physical line-continuations (`\` at end of
/// line) joined into a single string, tagged with the 1-indexed line number the
/// logical line *started* on.
pub(super) struct LogicalLine {
    pub(super) line_number: usize,
    pub(super) text: String,
    /// The first physical line, verbatim, for display and JSON.
    pub(super) raw: String,
}

/// Join physical lines ending in `\` into logical lines.
pub(super) fn logical_lines(content: &str) -> Vec<LogicalLine> {
    let mut out = Vec::new();
    let mut buf = String::new();
    let mut start = 0usize;
    let mut raw = String::new();

    for (idx, physical) in content.lines().enumerate() {
        if buf.is_empty() {
            start = idx + 1;
            raw = physical.to_string();
        }

        let trimmed = physical.trim_end();
        if let Some(head) = trimmed.strip_suffix('\\') {
            buf.push_str(head);
            buf.push(' ');
            continue;
        }

        buf.push_str(trimmed);
        out.push(LogicalLine {
            line_number: start,
            text: std::mem::take(&mut buf),
            raw: std::mem::take(&mut raw),
        });
    }

    if !buf.is_empty() {
        out.push(LogicalLine {
            line_number: start,
            text: buf,
            raw,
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

/// Remove `--hash=...` tokens from a joined requirement line.
pub(super) fn strip_hashes(line: &str) -> String {
    line.split_whitespace()
        .filter(|token| !token.starts_with("--hash"))
        .collect::<Vec<_>>()
        .join(" ")
}
