//! What an npm dependency specifier means.
//!
//! [`parse`] is the one place a package.json value is read: it either
//! addresses the npm registry (optionally through an `npm:` alias to another
//! package) or it does not, and then it says why. [`split_package`] is the one
//! place a `name@rest` string is split, shared by the alias grammar here and by
//! the lock-file readers' descriptors and locators.

pub use check_updates_core::unchecked::UncheckedClass;

/// A package.json dependency value, classified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Specifier<'a> {
    /// A range checked against the npm registry.
    Registry {
        /// Upstream package name, when the specifier names one explicitly
        /// (`npm:lodash@^4`). `None` means "whatever the table key says".
        alias: Option<&'a str>,
        /// The range part, with any alias prefix removed. An alias without a
        /// selector (`npm:left-pad`) reads as `*`, which is not a slice of the
        /// written value.
        range: &'a str,
    },
    /// Not checked against the registry, with the reason.
    Unchecked {
        class: UncheckedClass,
        reason: &'static str,
    },
}

/// Classify a package.json dependency value. Total: anything not recognized
/// lands in "unrecognized specifier" rather than vanishing.
///
/// An allow-list, not a deny-list. `VersionSpec::parse` never fails - anything
/// it does not recognise becomes `VersionSpec::Complex(text)` - so a deny-list
/// ships every specifier it forgot to the registry verbatim as a package name.
/// One did, and forgot pnpm `catalog:`, yarn berry `patch:`/`portal:`/`exec:`,
/// bare GitHub shorthand (`user/repo`), dist-tags (`latest`, `next`), tarball
/// paths and `npm:` aliases; npm's specifier grammar is open-ended, so it would
/// have kept forgetting new ones. The allow-list inverts the failure mode: an
/// unknown specifier is reported as unchecked before any registry query.
///
/// Bare selectors that could be dist-tags must match npm's loose range syntax.
/// Compound ranges still use a character filter so core can report ranges it
/// cannot model, such as `^17 || ^18`.
pub fn parse(raw: &str) -> Specifier<'_> {
    let s = raw.trim();
    let unchecked = |class, reason| Specifier::Unchecked { class, reason };

    if let Some(alias) = s.strip_prefix("npm:") {
        let (name, selector) = split_package(alias).unwrap_or((alias, "*"));
        if !is_package_name(name) {
            return unchecked(UncheckedClass::InvalidDeclaration, "malformed npm: alias");
        }
        if is_registry_range(selector) {
            return Specifier::Registry {
                alias: Some(name),
                range: selector,
            };
        }
        if is_comma_range(selector) {
            return unchecked(UncheckedClass::InvalidDeclaration, COMMA_RANGE);
        }
        // `npm:react@next` is a valid alias to a dist-tag, not a typo.
        if is_tag_candidate(selector.trim()) {
            return unchecked(
                UncheckedClass::UnsupportedSource,
                "npm: alias to a dist-tag; there is no range to compare",
            );
        }
        return unchecked(UncheckedClass::InvalidDeclaration, "malformed npm: alias");
    }

    if is_registry_range(s) {
        return Specifier::Registry {
            alias: None,
            range: s,
        };
    }
    if is_comma_range(s) {
        return unchecked(UncheckedClass::InvalidDeclaration, COMMA_RANGE);
    }

    let starts = |prefixes: &[&str]| prefixes.iter().any(|p| s.starts_with(p));
    if starts(&["workspace:"]) {
        return unchecked(UncheckedClass::LocalSource, "workspace package");
    }
    if starts(&["link:", "portal:"]) {
        return unchecked(
            UncheckedClass::LocalSource,
            "linked local directory; upstream releases not checked",
        );
    }
    if starts(&["file:", "./", "../", "/", "~/"]) {
        return unchecked(
            UncheckedClass::LocalSource,
            "local path or tarball; upstream releases not checked",
        );
    }
    if starts(&["catalog:"]) {
        return unchecked(
            UncheckedClass::UnsupportedSource,
            "pnpm catalog; its range lives in pnpm-workspace.yaml and is not checked",
        );
    }
    if starts(&["patch:"]) {
        return unchecked(UncheckedClass::UnsupportedSource, "yarn patch; not checked");
    }
    if starts(&[
        "git:",
        "git+",
        "git@",
        "github:",
        "gitlab:",
        "bitbucket:",
        "http://",
        "https://",
    ]) {
        return unchecked(
            UncheckedClass::UnsupportedSource,
            "git or URL source; newer commits or tags are not checked",
        );
    }
    if !s.contains(':') && s.contains('/') {
        return unchecked(
            UncheckedClass::UnsupportedSource,
            "GitHub shorthand; newer commits or tags are not checked",
        );
    }
    if is_tag_candidate(s) {
        return unchecked(
            UncheckedClass::UnsupportedSource,
            "dist-tag; there is no range to compare",
        );
    }
    unchecked(UncheckedClass::UnsupportedSource, "unrecognized specifier")
}

/// Split `name@rest`, where `name` may be scoped (`@scope/name@rest`): at the
/// first `@` after an optional leading one. A package name never contains
/// another `@`, so this is the only split that keeps a name intact whatever
/// the rest holds (`npm:foo@git+ssh://git@host/...`). `None` when there is no
/// separator.
pub fn split_package(text: &str) -> Option<(&str, &str)> {
    let start = usize::from(text.starts_with('@'));
    let at = text[start..].find('@')? + start;
    Some((&text[..at], &text[at + 1..]))
}

fn is_package_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 214 {
        return false;
    }
    let body = match name.strip_prefix('@') {
        // Scoped: exactly one `/`, both halves non-empty.
        Some(scoped) => match scoped.split_once('/') {
            Some((scope, pkg)) if !scope.is_empty() && !pkg.is_empty() && !pkg.contains('/') => {
                return scope.chars().chain(pkg.chars()).all(is_name_char);
            }
            _ => return false,
        },
        None => name,
    };
    body.chars().all(is_name_char)
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')
}

fn is_registry_range(range: &str) -> bool {
    let range = range.trim();
    if range.is_empty() {
        return true;
    }
    if is_tag_candidate(range) {
        // npm and pnpm try loose SemVer before treating a bare selector as a
        // tag. An x-range can omit minor and patch, but a prerelease suffix
        // needs all three components. Loose mode allows an omitted hyphen.
        // Compound forms are handled below.
        static BARE_RANGE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(
                r"(?x)\A ~? v* (?:[0-9]+|[xX*])
                    (?: \.(?:[0-9]+|[xX*])
                        (?: \.(?:[0-9]+|[xX*])
                            (?: -?[0-9A-Za-z-]+ (?:\.[0-9A-Za-z-]+)* )?
                        )?
                    )?
                  \z",
            )
            .expect("bare npm range regex is valid")
        });
        return BARE_RANGE.is_match(range);
    }
    is_range_shaped(range, false)
}

/// Comparators separated by commas, which npm range syntax does not have.
/// Strict node-semver rejects the range; loose parsing, which npm uses to
/// install, keeps or drops comparators depending on where the comma sits
/// (`>=1.2.3, <2.0.0` installs as `<2.0.0`). Reading it as both bounds would
/// report, and rewrite, a range npm does not apply.
fn is_comma_range(range: &str) -> bool {
    let range = range.trim();
    range.contains(',') && is_range_shaped(range, true)
}

const COMMA_RANGE: &str =
    "commas are outside strict npm range syntax; loose parsing can discard comparators";

/// Compound range text: at least one digit and only range characters. A
/// comma counts only when `comma` is set.
fn is_range_shaped(range: &str, comma: bool) -> bool {
    if !range.chars().any(|c| c.is_ascii_digit()) {
        return false;
    }
    range.chars().all(|c| {
        c.is_ascii_alphanumeric()
            || matches!(
                c,
                '.' | '-' | '+' | '^' | '~' | '<' | '>' | '=' | '*' | '|' | ' '
            )
            || (comma && c == ',')
    })
}

fn is_tag_candidate(spec: &str) -> bool {
    // npm permits the characters left alone by encodeURIComponent for tags,
    // after it has checked for file specs such as bare tarball names.
    !spec.is_empty()
        && !spec.ends_with(".tgz")
        && !spec.ends_with(".tar.gz")
        && spec
            .chars()
            .all(|c| is_name_char(c) || matches!(c, '!' | '~' | '*' | '\'' | '(' | ')'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_registry(spec: &str) -> bool {
        matches!(parse(spec), Specifier::Registry { .. })
    }

    #[test]
    fn non_registry_protocols_are_not_queried() {
        for spec in [
            "catalog:",
            "catalog:default",
            "patch:left-pad@1.0.0#./patch.diff",
            "portal:../pkg",
            "exec:./gen.js",
            "workspace:*",
            "link:../pkg",
            "file:../pkg",
            "git+ssh://git@github.com/u/r.git",
            "user/repo",
            "user/repo#semver:^1.0.0",
            "https://example.com/pkg.tgz",
            "latest",
            "next",
            "npm:",
            "npm:@scope@1.0.0",
            "npm:foo@git+ssh://git@github.com/u/r.git",
        ] {
            assert!(!is_registry(spec), "{spec} must not reach the registry");
        }
    }

    #[test]
    fn dist_tags_with_digits_are_reported_as_unsupported() {
        for spec in ["latest-9", "v17-lts", "next-14", "17-lts", "next_14"] {
            let alias = format!("npm:@scope/pkg@{spec}");
            for selector in [spec, &alias] {
                let Specifier::Unchecked { class, reason } = parse(selector) else {
                    panic!("{selector} reached the registry");
                };
                assert_eq!(class, UncheckedClass::UnsupportedSource);
                assert!(reason.contains("dist-tag"), "{selector}: {reason}");
            }
        }
    }

    #[test]
    fn plain_ranges_are_accepted_without_an_upstream_override() {
        for spec in [
            "^1.2.3",
            "~1.2",
            "1.x",
            ">=1.0.0 <2.0.0",
            "^17 || ^18",
            "1.2 - 2.3",
            "v17",
            "v17.0.0-lts",
            "1.2.3beta",
            "1.2.3-beta.1+build",
            "x.x",
            "*",
            "",
        ] {
            assert_eq!(
                parse(spec),
                Specifier::Registry {
                    alias: None,
                    range: spec
                }
            );
        }
    }

    #[test]
    fn comma_ranges_are_invalid_declarations() {
        for spec in [
            ">=1.2.3, <2.0.0",
            ">=1.2.3,<2.0.0",
            ">=1.2.3 , <2.0.0",
            "npm:foo@>=1.2.3, <2.0.0",
        ] {
            let Specifier::Unchecked { class, reason } = parse(spec) else {
                panic!("{spec} reached the registry");
            };
            assert_eq!(class, UncheckedClass::InvalidDeclaration, "{spec}");
            assert_eq!(reason, COMMA_RANGE, "{spec}");
        }
    }

    #[test]
    fn aliases_split_after_the_scope() {
        assert_eq!(
            parse(" npm:@scope/ui@~2.1.0 "),
            Specifier::Registry {
                alias: Some("@scope/ui"),
                range: "~2.1.0"
            }
        );
        assert_eq!(
            parse("npm:left-pad"),
            Specifier::Registry {
                alias: Some("left-pad"),
                range: "*"
            }
        );
        assert_eq!(
            parse("npm:left-pad@"),
            Specifier::Registry {
                alias: Some("left-pad"),
                range: ""
            }
        );
        assert_eq!(split_package("@a/b@1@2"), Some(("@a/b", "1@2")));
        assert_eq!(split_package("@a/b"), None);
    }
}
