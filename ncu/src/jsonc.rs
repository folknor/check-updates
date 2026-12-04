//! JSONC, as bun writes it.

/// Strip JSONC comments and trailing commas so `serde_json` can read the text.
///
/// Only the two extensions bun actually emits are handled: `//` and `/* */`
/// comments, and a trailing comma before `}` or `]`. String literals and their
/// escapes are respected, so a `//` inside a URL, a `/*` inside a hash, or a
/// `,` at the end of a string all survive.
///
/// Two passes on purpose: comments are removed first, then trailing commas are
/// found on comment-free text. A single pass would have to look ahead through
/// a comment sitting between a comma and its closing bracket, and getting that
/// wrong turns a legal lock file into a parse error.
pub fn strip_jsonc(input: &str) -> String {
    strip_trailing_commas(&strip_comments(input))
}

/// Remove `//` and `/* */` comments outside string literals. Line comments
/// keep their newline so serde_json's error positions still point at the
/// right line of the original file.
fn strip_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;

    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }

        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            '/' if chars.peek() == Some(&'/') => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut prev = '\0';
                for c in chars.by_ref() {
                    if prev == '*' && c == '/' {
                        break;
                    }
                    prev = c;
                }
                out.push(' ');
            }
            _ => out.push(c),
        }
    }

    out
}

/// Remove a `,` that is followed, after optional whitespace, by `}` or `]`.
/// Runs on comment-free text; string literals are skipped verbatim.
fn strip_trailing_commas(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;

    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }

        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            ',' => {
                let next = chars.clone().find(|c| !c.is_whitespace());
                if !matches!(next, Some('}') | Some(']')) {
                    out.push(c);
                }
            }
            _ => out.push(c),
        }
    }

    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn strip_jsonc_leaves_string_contents_alone() {
        let input = r#"{
  // leading
  "url": "https://x/y",
  /* c */ "a": [1, 2,],
}"#;
        let parsed: serde_json::Value = serde_json::from_str(&strip_jsonc(input)).unwrap();
        assert_eq!(parsed["url"], "https://x/y");
        assert_eq!(parsed["a"][1], 2);
    }

    #[test]
    fn strip_jsonc_survives_adversarial_strings_and_comment_placement() {
        // `/*` and `//` inside strings, an escaped quote, a comma that is the
        // last character of a string, and a comment sitting between a trailing
        // comma and its closing bracket.
        let input = r#"{
  "hash": "sha512-ab/*cd*/ef//gh",
  "quoted": "say \"hi\", // not a comment",
  "trailing": "ends with a comma,",
  "list": [1, 2, // last
  ],
  "obj": { "k": "v", /* done */ },
}"#;
        let parsed: serde_json::Value = serde_json::from_str(&strip_jsonc(input)).unwrap();
        assert_eq!(parsed["hash"], "sha512-ab/*cd*/ef//gh");
        assert_eq!(parsed["quoted"], "say \"hi\", // not a comment");
        assert_eq!(parsed["trailing"], "ends with a comma,");
        assert_eq!(parsed["list"][1], 2);
        assert_eq!(parsed["obj"]["k"], "v");
    }
}
