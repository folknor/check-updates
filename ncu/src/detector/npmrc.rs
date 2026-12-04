//! A project `.npmrc`, decoded once by the grammar npm and pnpm read it with.
//!
//! Both read the file through npm's `ini` package, and npm's config loader
//! then expands environment references. Every consumer reads the decoded
//! value from here, so a lock flag and a registry selector can never read
//! one line two ways. What the file alone cannot settle stays visible as a
//! typed value rather than collapsing into "not set".
//!
//! The `ini` rules reproduced: lines split on line breaks; a line whose first
//! non-blank character is `;` or `#` is a comment; `[name]` at the start of a
//! line opens a section, whose keys are not top-level settings, and whose
//! first dotted part becomes an object at the top level; `key=value` splits
//! at the first `=`, a line without one sets the key to `true`; both sides
//! are decoded: trimmed, a value wrapped in matching quotes is unquoted (and
//! JSON-decoded), otherwise an unescaped `;` or `#` ends it and `\;`, `\#`,
//! `\\` are escapes; a key ending in `[]` makes the setting a list.

/// One setting's value as the file determines it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Value {
    Scalar(String),
    /// A list (`key[]`) or an object (a section of that name): not a value
    /// any selector or flag accepts, but not an absence either.
    NonScalar,
    /// Holds an environment reference, which the file alone cannot resolve.
    Unresolved,
}

#[derive(Debug, Default)]
pub(super) struct Npmrc {
    /// Each setting line in file order, marked when it makes the key a list
    /// or an object for good.
    entries: Vec<(String, Value, bool)>,
    /// A key holds an environment reference, so any setting may be hidden
    /// behind it.
    unresolved_key: bool,
}

impl Npmrc {
    pub(super) fn parse(content: &str) -> Self {
        let mut npmrc = Self::default();
        let mut in_section = false;
        for line in content.split(['\r', '\n']) {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with([';', '#']) {
                continue;
            }
            if let Some(section) = section_header(line) {
                in_section = true;
                let section = unquote(section);
                let first = first_dotted_part(&section);
                if has_env(&first) {
                    npmrc.unresolved_key = true;
                } else {
                    npmrc.entries.push((first, Value::NonScalar, true));
                }
                continue;
            }
            if in_section {
                continue;
            }
            let (raw_key, raw_value) = match line.split_once('=') {
                Some((key, value)) => (key, Some(value)),
                None => (line, None),
            };
            if raw_key.is_empty() {
                // `ini` matches no rule for a line starting with `=`.
                continue;
            }
            let key = unquote(raw_key);
            if has_env(&key) {
                npmrc.unresolved_key = true;
                continue;
            }
            let (key, list) = match key.strip_suffix("[]") {
                Some(stripped) if key.len() > 2 => (stripped.to_string(), true),
                _ => (key, false),
            };
            let value = if list {
                Value::NonScalar
            } else {
                match raw_value.map(decode_value) {
                    None => Value::Scalar("true".to_string()),
                    Some(Decoded::Text(text)) if has_env(&text) => Value::Unresolved,
                    Some(Decoded::Text(text)) => Value::Scalar(text),
                    Some(Decoded::Structured) => Value::NonScalar,
                }
            };
            npmrc.entries.push((key, value, list));
        }
        npmrc
    }

    /// The setting `key` as the whole file determines it: `None` when no
    /// line sets it. A list (`key[]`, to which `ini` appends every later line
    /// of the key) or a section (folded into the top level after parsing)
    /// wins wherever it stands; otherwise the last line wins.
    pub(super) fn get(&self, key: &str) -> Option<Value> {
        if self.unresolved_key {
            return Some(Value::Unresolved);
        }
        let mut found = None;
        for (_, value, sticky) in self.entries.iter().filter(|(k, _, _)| k == key) {
            if *sticky {
                return Some(Value::NonScalar);
            }
            found = Some(value.clone());
        }
        found
    }

    /// Every top-level key the file sets, in file order, each once.
    pub(super) fn keys(&self) -> Vec<&str> {
        let mut keys: Vec<&str> = Vec::new();
        for (key, _, _) in &self.entries {
            if !keys.contains(&key.as_str()) {
                keys.push(key);
            }
        }
        keys
    }

    /// Whether some key may be any setting at all.
    pub(super) fn has_unresolved_key(&self) -> bool {
        self.unresolved_key
    }

    /// A Boolean setting: `Ok(None)` when unset. npm trims the value and
    /// reads an empty one as `true`; anything else that is not `true` or
    /// `false` is an error.
    pub(super) fn flag(&self, key: &str) -> Result<Option<bool>, String> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::Scalar(text)) => match text.trim() {
                "true" | "" => Ok(Some(true)),
                "false" => Ok(Some(false)),
                other => Err(format!(
                    ".npmrc sets `{key}` to {other:?}, which is not a boolean"
                )),
            },
            Some(Value::NonScalar) => Err(format!(".npmrc sets `{key}` to a list or section")),
            Some(Value::Unresolved) => {
                Err(format!(".npmrc `{key}` depends on an environment variable"))
            }
        }
    }
}

/// `ini`'s section rule, anchored at the start of the untrimmed line.
fn section_header(line: &str) -> Option<&str> {
    let rest = line.strip_prefix('[')?;
    let end = rest.find(']')?;
    rest[end + 1..].trim().is_empty().then(|| &rest[..end])
}

/// The first part of a section name split at unescaped dots.
fn first_dotted_part(section: &str) -> String {
    let mut part = String::new();
    let mut chars = section.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'.') => {
                part.push('.');
                chars.next();
            }
            '.' => break,
            c => part.push(c),
        }
    }
    part
}

enum Decoded {
    Text(String),
    /// A quoted value that decodes to a JSON array or object.
    Structured,
}

/// `ini`'s `unsafe` for keys, whose structured results are kept as text.
fn unquote(raw: &str) -> String {
    match decode_value(raw) {
        Decoded::Text(text) => text,
        Decoded::Structured => raw.trim().to_string(),
    }
}

/// `ini`'s `unsafe`: the quote test runs on the whole trimmed value first, so
/// `"false" # off` is not quoted and keeps its quotes once the comment is cut.
fn decode_value(raw: &str) -> Decoded {
    let value = raw.trim();
    let quoted = !value.is_empty()
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')));
    if quoted {
        let candidate = if value.starts_with('\'') {
            value.get(1..value.len().saturating_sub(1)).unwrap_or("")
        } else {
            value
        };
        return match serde_json::from_str::<serde_json::Value>(candidate) {
            Ok(serde_json::Value::String(text)) => Decoded::Text(text),
            Ok(serde_json::Value::Array(_) | serde_json::Value::Object(_)) => Decoded::Structured,
            Ok(other) => Decoded::Text(other.to_string()),
            Err(_) => Decoded::Text(candidate.to_string()),
        };
    }
    let mut text = String::new();
    let mut escaped = false;
    for c in value.chars() {
        if escaped {
            if !matches!(c, '\\' | ';' | '#') {
                text.push('\\');
            }
            text.push(c);
            escaped = false;
        } else if matches!(c, ';' | '#') {
            break;
        } else if c == '\\' {
            escaped = true;
        } else {
            text.push(c);
        }
    }
    if escaped {
        text.push('\\');
    }
    Decoded::Text(text.trim().to_string())
}

/// Whether `text` holds an environment reference npm would expand: `${NAME}`
/// or `${NAME?}`, NAME free of `$`, `{`, `}` and `?`, not escaped by an odd
/// run of backslashes.
fn has_env(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while let Some(offset) = text[i..].find("${") {
        let start = i + offset;
        let backslashes = bytes[..start]
            .iter()
            .rev()
            .take_while(|b| **b == b'\\')
            .count();
        let rest = &text[start + 2..];
        let name_len = rest.find(['$', '{', '}', '?']).unwrap_or(rest.len());
        let after = &rest[name_len..];
        let closes = after.starts_with('}') || after.starts_with("?}");
        if name_len > 0 && closes && backslashes % 2 == 0 {
            return true;
        }
        i = start + 2;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(content: &str, key: &str) -> Option<Value> {
        Npmrc::parse(content).get(key)
    }

    fn scalar(text: &str) -> Option<Value> {
        Some(Value::Scalar(text.to_string()))
    }

    #[test]
    fn inline_comments_end_unquoted_values() {
        assert_eq!(
            value("package-lock=false # off", "package-lock"),
            scalar("false")
        );
        assert_eq!(
            value("package-lock=false;off", "package-lock"),
            scalar("false")
        );
        assert_eq!(value(r"a=x\;y\#z", "a"), scalar("x;y#z"));
        assert_eq!(value(r"a=x\qy", "a"), scalar(r"x\qy"));
        assert_eq!(value("  # whole line\na=1", "a"), scalar("1"));
    }

    #[test]
    fn quotes_are_judged_on_the_whole_value() {
        assert_eq!(value(r#"a="x # y""#, "a"), scalar("x # y"));
        assert_eq!(value("a='x ; y'", "a"), scalar("x ; y"));
        assert_eq!(value(r#"a="false""#, "a"), scalar("false"));
        assert_eq!(
            value(r#"package-lock="false" # off"#, "package-lock"),
            scalar(r#""false""#)
        );
        assert_eq!(value("a='[1]'", "a"), Some(Value::NonScalar));
    }

    #[test]
    fn flags_follow_npm_boolean_parsing() {
        let npmrc = Npmrc::parse("a=false # off\nb=\nc\nd=maybe\ne[]=false\n");
        assert_eq!(npmrc.flag("a"), Ok(Some(false)));
        assert_eq!(npmrc.flag("b"), Ok(Some(true)));
        assert_eq!(npmrc.flag("c"), Ok(Some(true)));
        assert!(npmrc.flag("d").is_err());
        assert!(npmrc.flag("e").is_err());
        assert_eq!(npmrc.flag("missing"), Ok(None));
    }

    #[test]
    fn lists_and_sections_are_not_scalars() {
        assert_eq!(
            value("registry[]=https://a/\nregistry=https://b/", "registry"),
            Some(Value::NonScalar)
        );
        assert_eq!(
            value("registry=https://a/\n[registry.custom]\nx=1", "registry"),
            Some(Value::NonScalar)
        );
        // A quoted object is an ordinary value a later line replaces.
        assert_eq!(
            value("registry='{}'\nregistry=https://b/", "registry"),
            scalar("https://b/")
        );
        assert_eq!(
            Npmrc::parse(r#"package-lock=" false ""#).flag("package-lock"),
            Ok(Some(false))
        );
        // Keys inside a section are not top-level settings.
        assert_eq!(value("[sec]\nregistry=https://a/", "registry"), None);
        // An indented bracket line is a key, not a section.
        assert_eq!(
            value("  [sec]\nregistry=https://a/", "registry"),
            scalar("https://a/")
        );
    }

    #[test]
    fn environment_references_are_unresolved() {
        assert_eq!(
            value("registry=${REG}", "registry"),
            Some(Value::Unresolved)
        );
        assert_eq!(
            value("registry=${REG?}/x", "registry"),
            Some(Value::Unresolved)
        );
        // Escaped references stay literal; `\\` decodes to the one
        // backslash that escapes the reference.
        assert_eq!(value(r"registry=\${REG}", "registry"), scalar(r"\${REG}"));
        assert_eq!(value(r"a=\\${REG}", "a"), scalar(r"\${REG}"));
        assert_eq!(value(r"a=\\\\${REG}", "a"), Some(Value::Unresolved));
        assert_eq!(value("a=${}", "a"), scalar("${}"));
        let npmrc = Npmrc::parse("${KEY}=https://a/\npackage-lock=false");
        assert!(npmrc.has_unresolved_key());
        assert!(npmrc.flag("package-lock").is_err());
    }
}
