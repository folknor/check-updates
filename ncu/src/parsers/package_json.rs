use anyhow::{Context, Result};
use check_updates_core::manifest::{ManifestSource, substring_span};
use check_updates_core::version::RequirementSyntax;
use check_updates_core::{Dependency, VersionSpec};
use std::collections::HashMap;
use std::fs;
use std::ops::Range;
use std::path::Path;

pub struct PackageJsonParser;

impl PackageJsonParser {
    pub fn new() -> Self {
        Self
    }

    /// Every declaration in a package.json: the ones checked against the
    /// registry, and the ones that are not, each with its reason. Nothing is
    /// dropped - `resolution-principles` rule 3.
    pub fn parse_all(&self, path: &Path) -> Result<(Vec<Dependency>, Vec<Unchecked>)> {
        let registries = crate::detector::RegistryConfig::for_manifest(path);
        self.parse_with_registries(path, &registries)
    }

    pub fn parse_with_registries(
        &self,
        path: &Path,
        registries: &crate::detector::RegistryConfig,
    ) -> Result<(Vec<Dependency>, Vec<Unchecked>)> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read {}", path.display()))?;

        let parsed: serde_json::Value = serde_json::from_str(&content)
            .with_context(|| format!("Failed to parse JSON in {}", path.display()))?;

        let source = ManifestSource::new(path, &content);
        let offsets = declaration_offsets(&content)?;
        let mut deps = Vec::new();
        let mut unchecked = Vec::new();

        // Each section is parsed under its own name so that the resulting
        // `Dependency` records which table it came from.
        for section in SECTIONS {
            match parsed.get(section) {
                None => {}
                Some(serde_json::Value::Object(table)) => {
                    deps.extend(Self::parse_deps(
                        table,
                        section,
                        path,
                        &content,
                        source.as_ref(),
                        offsets.get(section),
                        &mut unchecked,
                    ));
                }
                Some(other) => unchecked.push(Unchecked {
                    file: path.to_path_buf(),
                    section: section.to_string(),
                    key: section.to_string(),
                    raw: other.clone(),
                    class: UncheckedClass::InvalidDeclaration,
                    reason: "the section is not an object".to_string(),
                }),
            }
        }

        for dep in &mut deps {
            dep.source = registries.source(&dep.name);
        }
        Ok((deps, unchecked))
    }

    fn parse_deps(
        deps: &serde_json::Map<String, serde_json::Value>,
        section: &str,
        source_file: &Path,
        content: &str,
        source: Option<&ManifestSource>,
        offsets: Option<&KeyOffsets>,
        unchecked: &mut Vec<Unchecked>,
    ) -> Vec<Dependency> {
        let mut result = Vec::new();

        for (key, version_value) in deps {
            let skip = |class, reason: &str| Unchecked {
                file: source_file.to_path_buf(),
                section: section.to_string(),
                key: key.clone(),
                raw: version_value.clone(),
                class,
                reason: reason.to_string(),
            };
            let Some(version_str) = version_value.as_str() else {
                unchecked.push(skip(
                    UncheckedClass::InvalidDeclaration,
                    "the value is not a string",
                ));
                continue;
            };
            {
                // Allow-list, not deny-list: see `classify_specifier`.
                let Some(specifier) = classify_specifier(version_str) else {
                    let (class, reason) = explain_unchecked(version_str);
                    unchecked.push(skip(class, reason));
                    continue;
                };

                // A range `classify_specifier` accepted is a valid registry
                // range even when core cannot model it (`^17 || ^18`): it stays
                // a checked row, reported against latest and never rewritten.
                let version_spec = Self::parse_npm_version(specifier.range)
                    .unwrap_or_else(|_| VersionSpec::Complex(specifier.range.to_string()));
                {
                    let found = offsets.and_then(|keys| keys.get(key)).copied();
                    let line_number =
                        found.map(|(key, _)| content[..key].matches('\n').count() + 1);
                    let location = found
                        .and_then(|(_, start)| {
                            let relative = substring_span(version_str, specifier.range.trim())?;
                            let body_start = start + 1;
                            let body = content.get(start..)?.strip_prefix('"')?;
                            let span = encoded_range(body, version_str, relative)?;
                            source?.locate(
                                body_start + span.start..body_start + span.end,
                                RequirementSyntax::Npm,
                            )
                        })
                        .or_else(|| {
                            let (key, value) = found?;
                            source?.identify(key..value)
                        });

                    let (name, manifest_key) = match specifier.upstream {
                        Some(upstream) if upstream != key.as_str() => {
                            (upstream.to_string(), Some(key.clone()))
                        }
                        _ => (key.clone(), None),
                    };

                    result.push(Dependency {
                        name,
                        version_spec,
                        source_file: source_file.to_path_buf(),
                        line_number,
                        original_line: String::new(),
                        location,
                        manifest_key,
                        source: check_updates_core::types::Source::Npm,
                        section: Some(section.to_string()),
                    });
                }
            }
        }

        result
    }

    /// Parse npm version spec into VersionSpec
    fn parse_npm_version(s: &str) -> Result<VersionSpec> {
        let s = s.trim();

        // npm uses same caret/tilde semantics
        // ^1.2.3, ~1.2.3, >=1.0.0, 1.2.3, etc.
        VersionSpec::parse(s).map_err(|e| anyhow::anyhow!("{e}"))
    }
}

type KeyOffsets = HashMap<String, (usize, usize)>;

/// Locate keys in the same top-level objects used by serde_json. Reset a
/// section or key on each duplicate so the offsets follow serde's last value.
fn declaration_offsets(content: &str) -> Result<HashMap<&'static str, KeyOffsets>> {
    let mut chars = content.char_indices();
    let mut depth = 0;
    let mut section = None;
    let mut sections = HashMap::<_, KeyOffsets>::new();

    while let Some((start, ch)) = chars.next() {
        match ch {
            '{' | '[' => depth += 1,
            '}' | ']' => depth -= 1,
            '"' => {
                let end = loop {
                    let (offset, ch) = chars.next().context("Unterminated JSON string")?;
                    match ch {
                        '"' => break offset,
                        '\\' => {
                            chars.next();
                        }
                        _ => {}
                    }
                };
                if (depth == 1 || (depth == 2 && section.is_some()))
                    && let Some(value) = content[end + 1..].trim_start().strip_prefix(':')
                {
                    let key = serde_json::from_str::<String>(&content[start..=end])?;
                    let value = value.trim_start();
                    if depth == 1 {
                        section = SECTIONS.into_iter().find(|name| *name == key);
                        if let Some(name) = section {
                            sections.remove(name);
                            if value.starts_with('{') {
                                sections.insert(name, HashMap::new());
                            }
                        }
                    } else if let Some(keys) = section.and_then(|name| sections.get_mut(name)) {
                        keys.insert(key, (start, content.len() - value.len()));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(sections)
}

/// Map decoded string boundaries through validated JSON escapes. The decoded
/// value came from the same key, including when the key was repeated.
fn encoded_range(raw: &str, decoded: &str, span: Range<usize>) -> Option<Range<usize>> {
    let mut offset = 0;
    let mut start = None;
    for (index, ch) in decoded.char_indices() {
        if index == span.start {
            start = Some(offset);
        }
        if index == span.end {
            return Some(start?..offset);
        }
        let tail = raw.get(offset..)?;
        offset += if tail.starts_with("\\u") {
            if ch.len_utf8() == 4 { 12 } else { 6 }
        } else if tail.starts_with('\\') {
            2
        } else {
            ch.len_utf8()
        };
    }
    (span.end == decoded.len()).then_some(start?..offset)
}

/// Why a declaration was not checked, coarsely: what the user can do about it
/// differs per class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum UncheckedClass {
    /// A package from this repository or disk (`workspace:`, `link:`,
    /// `file:`, `portal:`, a path). It may still be a copy of a published
    /// package with newer releases; ncu cannot tell which one.
    LocalSource,
    /// A source ncu does not resolve: a pnpm catalog, git, a URL, a yarn
    /// patch, a dist-tag, or an unrecognized protocol.
    UnsupportedSource,
    /// The project's registry settings select a registry other than the
    /// public npm endpoints for this package.
    AlternateRegistry,
    /// The registry the package resolves from could not be established:
    /// unreadable registry settings, or a lock tarball on an unknown host.
    AmbiguousRegistry,
    /// Not a valid declaration: a non-string value, a section that is not an
    /// object, a malformed alias or range.
    InvalidDeclaration,
}

/// A declaration that was read but not checked against the registry.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Unchecked {
    pub file: std::path::PathBuf,
    pub section: String,
    pub key: String,
    /// The declared value as written.
    pub raw: serde_json::Value,
    pub class: UncheckedClass,
    pub reason: String,
}

/// Classify a string specifier `classify_specifier` refused. Total: anything
/// not recognized lands in "unrecognized specifier" rather than vanishing.
fn explain_unchecked(spec: &str) -> (UncheckedClass, &'static str) {
    let s = spec.trim();
    let starts = |prefixes: &[&str]| prefixes.iter().any(|p| s.starts_with(p));

    if starts(&["workspace:"]) {
        return (UncheckedClass::LocalSource, "workspace package");
    }
    if starts(&["link:", "portal:"]) {
        return (
            UncheckedClass::LocalSource,
            "linked local directory; upstream releases not checked",
        );
    }
    if starts(&["file:", "./", "../", "/", "~/"]) {
        return (
            UncheckedClass::LocalSource,
            "local path or tarball; upstream releases not checked",
        );
    }
    if starts(&["catalog:"]) {
        return (
            UncheckedClass::UnsupportedSource,
            "pnpm catalog; its range lives in pnpm-workspace.yaml and is not checked",
        );
    }
    if starts(&["patch:"]) {
        return (UncheckedClass::UnsupportedSource, "yarn patch; not checked");
    }
    if let Some(alias) = s.strip_prefix("npm:") {
        // `npm:react@next` is a valid alias to a dist-tag, not a typo.
        let (name, selector) = split_alias(alias);
        if is_package_name(name) && is_tag_candidate(selector.trim()) {
            return (
                UncheckedClass::UnsupportedSource,
                "npm: alias to a dist-tag; there is no range to compare",
            );
        }
        return (UncheckedClass::InvalidDeclaration, "malformed npm: alias");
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
        return (
            UncheckedClass::UnsupportedSource,
            "git or URL source; newer commits or tags are not checked",
        );
    }
    if !s.contains(':') && s.contains('/') {
        return (
            UncheckedClass::UnsupportedSource,
            "GitHub shorthand; newer commits or tags are not checked",
        );
    }
    if is_tag_candidate(s) {
        return (
            UncheckedClass::UnsupportedSource,
            "dist-tag; there is no range to compare",
        );
    }
    (UncheckedClass::UnsupportedSource, "unrecognized specifier")
}

/// A package.json specifier we are prepared to resolve against the npm registry.
pub struct RegistrySpecifier<'a> {
    /// Upstream package name, when the specifier names one explicitly
    /// (`npm:lodash@^4`). `None` means "whatever the table key says".
    pub upstream: Option<&'a str>,
    /// The semver range part, with any alias prefix removed.
    pub range: &'a str,
}

/// Decide whether a package.json specifier addresses the npm registry, and if
/// so under which name and range.
///
/// This replaced a deny-list (`git`/`file:`/`link:`/`workspace:`/`github:`/
/// `://`). A deny-list cannot work here, for a structural reason:
/// `VersionSpec::parse` never fails - anything it does not recognise becomes
/// `VersionSpec::Complex(text)` - so every specifier the deny-list forgot was
/// shipped to the registry verbatim as a package name. The list forgot pnpm
/// `catalog:`, yarn berry `patch:`/`portal:`/`exec:`, bare GitHub shorthand
/// (`user/repo`), dist-tags (`latest`, `next`), tarball paths and `npm:`
/// aliases; npm's specifier grammar is open-ended, so it would have kept
/// forgetting new ones. The allow-list inverts the failure mode: an unknown
/// specifier is reported as unchecked before any registry query.
///
/// Bare selectors that could be dist-tags must match npm's loose range syntax.
/// Compound ranges still use a character filter so core can report ranges it
/// cannot model, such as `^17 || ^18`.
pub fn classify_specifier(version_str: &str) -> Option<RegistrySpecifier<'_>> {
    let s = version_str.trim();

    if let Some(rest) = s.strip_prefix("npm:") {
        let (name, range) = split_alias(rest);
        if !is_package_name(name) || !is_registry_range(range) {
            return None;
        }
        return Some(RegistrySpecifier {
            upstream: Some(name),
            range,
        });
    }

    if is_registry_range(s) {
        Some(RegistrySpecifier {
            upstream: None,
            range: s,
        })
    } else {
        None
    }
}

fn split_alias(alias: &str) -> (&str, &str) {
    match alias.rsplit_once('@') {
        Some((name, selector)) if !name.is_empty() => (name, selector),
        _ => (alias, "*"),
    }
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
    if !range.chars().any(|c| c.is_ascii_digit()) {
        return false;
    }
    range.chars().all(|c| {
        c.is_ascii_alphanumeric()
            || matches!(
                c,
                '.' | '-' | '+' | '^' | '~' | '<' | '>' | '=' | '*' | '|' | ',' | ' '
            )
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

/// package.json dependency tables ncu reads and writes, in file-conventional order.
pub const SECTIONS: [&str; 4] = [
    "dependencies",
    "devDependencies",
    "peerDependencies",
    "optionalDependencies",
];

impl Default for PackageJsonParser {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn test_parse_dependencies() -> Result<()> {
        let mut file = NamedTempFile::new()?;
        writeln!(
            file,
            r#"{{
  "name": "test",
  "dependencies": {{
    "express": "^4.18.0",
    "lodash": "~4.17.0"
  }},
  "devDependencies": {{
    "typescript": "^5.0.0"
  }}
}}"#
        )?;

        let parser = PackageJsonParser::new();
        let (deps, _) = parser.parse_all(file.path())?;

        assert_eq!(deps.len(), 3);

        let express = deps.iter().find(|d| d.name == "express").unwrap();
        assert_eq!(express.version_spec.version_string().unwrap(), "4.18.0");

        Ok(())
    }

    #[test]
    fn test_skip_git_deps() -> Result<()> {
        let mut file = NamedTempFile::new()?;
        writeln!(
            file,
            r#"{{
  "dependencies": {{
    "express": "^4.18.0",
    "my-pkg": "git+https://github.com/user/repo.git",
    "local": "file:../local"
  }}
}}"#
        )?;

        let parser = PackageJsonParser::new();
        let (deps, _) = parser.parse_all(file.path())?;

        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].name, "express");

        Ok(())
    }

    // Nothing a manifest declares disappears: every declaration ncu does not
    // check comes back with a reason class.
    #[test]
    fn unchecked_declarations_are_returned_with_a_reason() -> Result<()> {
        let mut file = NamedTempFile::new()?;
        writeln!(
            file,
            r#"{{
  "dependencies": {{
    "express": "^4.18.0",
    "ws": "workspace:*",
    "vendored": "file:vendor/lodash-4.17.20.tgz",
    "cat": "catalog:",
    "gh": "user/repo#v1",
    "tag": "latest",
    "weird": "exec:./gen.js",
    "obj": {{ "version": "1" }},
    "react": "npm:react@next",
    "union": "^17 || ^18"
  }},
  "peerDependencies": ["not", "an", "object"]
}}"#
        )?;

        let (deps, unchecked) = PackageJsonParser::new().parse_all(file.path())?;
        // express, and the union range: valid even though core cannot model it.
        assert_eq!(deps.len(), 2, "{deps:?}");

        let class = |key: &str| {
            unchecked
                .iter()
                .find(|u| u.key == key)
                .map(|u| u.class)
                .unwrap_or_else(|| panic!("{key} missing from {unchecked:?}"))
        };
        assert_eq!(class("ws"), UncheckedClass::LocalSource);
        assert_eq!(class("vendored"), UncheckedClass::LocalSource);
        assert_eq!(class("cat"), UncheckedClass::UnsupportedSource);
        assert_eq!(class("gh"), UncheckedClass::UnsupportedSource);
        assert_eq!(class("tag"), UncheckedClass::UnsupportedSource);
        assert_eq!(class("weird"), UncheckedClass::UnsupportedSource);
        assert_eq!(class("obj"), UncheckedClass::InvalidDeclaration);
        assert_eq!(
            class("peerDependencies"),
            UncheckedClass::InvalidDeclaration
        );
        assert_eq!(class("react"), UncheckedClass::UnsupportedSource);
        assert_eq!(unchecked.len(), 9);
        Ok(())
    }

    #[test]
    fn npm_alias_reports_the_upstream_name_and_keeps_the_local_key() -> Result<()> {
        let mut file = NamedTempFile::new()?;
        writeln!(
            file,
            r#"{{
  "dependencies": {{
    "lodash4": "npm:lodash@^4.17.0",
    "ui": "npm:@scope/ui@~2.1.0",
    "whole": "npm:left-pad"
  }}
}}"#
        )?;

        let (deps, _) = PackageJsonParser::new().parse_all(file.path())?;
        assert_eq!(deps.len(), 3);

        let lodash = deps.iter().find(|d| d.name == "lodash").unwrap();
        assert_eq!(lodash.manifest_key.as_deref(), Some("lodash4"));
        assert_eq!(lodash.version_spec.version_string().unwrap(), "4.17.0");

        let ui = deps.iter().find(|d| d.name == "@scope/ui").unwrap();
        assert_eq!(ui.manifest_key.as_deref(), Some("ui"));

        let whole = deps.iter().find(|d| d.name == "left-pad").unwrap();
        assert_eq!(whole.manifest_key.as_deref(), Some("whole"));
        assert!(matches!(whole.version_spec, VersionSpec::Any));

        Ok(())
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
        ] {
            assert!(
                classify_specifier(spec).is_none(),
                "{spec} must not reach the registry"
            );
        }
    }

    #[test]
    fn dist_tags_with_digits_are_reported_as_unsupported() {
        for spec in ["latest-9", "v17-lts", "next-14", "17-lts", "next_14"] {
            assert!(classify_specifier(spec).is_none(), "{spec}");
            let alias = format!("npm:@scope/pkg@{spec}");
            assert!(classify_specifier(&alias).is_none(), "{alias}");
            for selector in [spec, &alias] {
                let (class, reason) = explain_unchecked(selector);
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
            let parsed = classify_specifier(spec).unwrap_or_else(|| panic!("{spec}"));
            assert!(parsed.upstream.is_none());
            assert_eq!(parsed.range, spec);
        }
    }

    #[test]
    fn an_alias_whose_key_equals_the_upstream_name_carries_no_manifest_key() -> Result<()> {
        let mut file = NamedTempFile::new()?;
        writeln!(
            file,
            r#"{{
  "dependencies": {{
    "lodash": "npm:lodash@^4.17.0"
  }}
}}"#
        )?;

        let (deps, _) = PackageJsonParser::new().parse_all(file.path())?;
        assert_eq!(deps[0].name, "lodash");
        assert_eq!(deps[0].manifest_key, None);

        Ok(())
    }

    #[test]
    fn same_package_in_two_sections_keeps_its_own_section_and_line() -> Result<()> {
        let mut file = NamedTempFile::new()?;
        writeln!(
            file,
            r#"{{
  "dependencies": {{ "react": "^18.0.0" }},
  "peerDependencies": {{
    "react": "^17.0.0"
  }}
}}"#
        )?;

        let parser = PackageJsonParser::new();
        let (deps, _) = parser.parse_all(file.path())?;

        let runtime = deps
            .iter()
            .find(|d| d.section.as_deref() == Some("dependencies"))
            .unwrap();
        let peer = deps
            .iter()
            .find(|d| d.section.as_deref() == Some("peerDependencies"))
            .unwrap();

        assert_eq!(runtime.name, "react");
        assert_eq!(peer.name, "react");
        assert_eq!(runtime.line_number, Some(2));
        assert_eq!(peer.line_number, Some(4));

        Ok(())
    }

    #[test]
    fn line_lookup_ignores_nested_sections_and_decodes_keys() {
        let content = r#"{
  "metadata": {"dependencies": {"react": "^19.0.0"}},
  "dependencies": {"re\u0061ct": "^18.0.0"}
}"#;

        assert_eq!(
            declaration_offsets(content).unwrap()["dependencies"]
                .get("react")
                .map(|(offset, _)| content[..*offset].matches('\n').count() + 1),
            Some(3)
        );
    }
}
