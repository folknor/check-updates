use crate::specifier::{self, Specifier};
use anyhow::{Context, Result};
use check_updates_core::manifest::{ManifestSource, substring_span};
pub use check_updates_core::unchecked::UncheckedClass;
use check_updates_core::version::RequirementSyntax;
use check_updates_core::{Dependency, VersionSpec};
use std::collections::HashMap;
use std::fs;
use std::ops::Range;
use std::path::Path;

pub type Unchecked = check_updates_core::unchecked::Unchecked<serde_json::Value>;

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
                        (&content, source.as_ref()),
                        offsets.get(section),
                        registries,
                        &mut unchecked,
                    ));
                }
                Some(other) => unchecked.push(Unchecked {
                    file: path.to_path_buf(),
                    section: section.to_string(),
                    key: section.to_string(),
                    raw: other.clone(),
                    package: None,
                    registry: None,
                    class: UncheckedClass::InvalidDeclaration,
                    reason: "the section is not an object".to_string(),
                }),
            }
        }

        Ok((deps, unchecked))
    }

    fn parse_deps(
        deps: &serde_json::Map<String, serde_json::Value>,
        section: &str,
        source_file: &Path,
        (content, source): (&str, Option<&ManifestSource>),
        offsets: Option<&KeyOffsets>,
        registries: &crate::detector::RegistryConfig,
        unchecked: &mut Vec<Unchecked>,
    ) -> Vec<Dependency> {
        let mut result = Vec::new();

        for (key, version_value) in deps {
            let skip = |class, reason: &str| Unchecked {
                file: source_file.to_path_buf(),
                section: section.to_string(),
                key: key.clone(),
                raw: version_value.clone(),
                package: None,
                registry: None,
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
                let (alias, range) = match specifier::parse(version_str) {
                    Specifier::Registry { alias, range } => (alias, range),
                    Specifier::Unchecked { class, reason } => {
                        unchecked.push(skip(class, reason));
                        continue;
                    }
                };

                // A range the specifier grammar accepted is a valid registry
                // range even when core cannot model it (`^17 || ^18`): it stays
                // a checked row, reported against latest and never rewritten.
                let version_spec = Self::parse_npm_version(range)
                    .unwrap_or_else(|_| VersionSpec::Complex(range.to_string()));
                {
                    let found = offsets.and_then(|keys| keys.get(key)).copied();
                    let line_number =
                        found.map(|(key, _)| content[..key].matches('\n').count() + 1);
                    let location = found
                        .and_then(|(_, start)| {
                            let relative = substring_span(version_str, range.trim())?;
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

                    let (name, manifest_key) = match alias {
                        Some(upstream) if upstream != key.as_str() => {
                            (upstream.to_string(), Some(key.clone()))
                        }
                        _ => (key.clone(), None),
                    };
                    let registry = registries.source_for_declaration(&name, alias.is_some());

                    result.push(Dependency {
                        name,
                        version_spec,
                        source_file: source_file.to_path_buf(),
                        line_number,
                        // The specifier exactly as written: the lock readers
                        // compare it with the range each lock recorded.
                        original_line: version_str.to_string(),
                        location,
                        manifest_key,
                        source: registry,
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
