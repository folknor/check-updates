use super::pep508;
use super::requirements::IndexOptions;
use super::{Dependency, DependencyParser, ManifestFile};
use anyhow::{Context, Result};
use check_updates_core::VersionSpec;
use check_updates_core::manifest::{CondaPrefix, substring_span};
use check_updates_core::types::Source;
use check_updates_core::unchecked::{ParsedDeclarations, Unchecked, UncheckedClass};
use check_updates_core::version::RequirementSyntax;
use serde_yaml::Value;
use std::path::Path;

/// Parser for conda environment.yml files.
pub struct CondaParser;

impl Default for CondaParser {
    fn default() -> Self {
        Self::new()
    }
}

/// Locates items in the top-level block sequence in lockstep with the parsed
/// YAML. Stop assigning lines when the source layout cannot be matched, since
/// searching ahead could land on an unrelated entry with the same text.
struct YamlCursor<'a> {
    lines: std::iter::Enumerate<std::str::SplitInclusive<'a, char>>,
    dependency_indent: Option<usize>,
    active: bool,
}

impl<'a> YamlCursor<'a> {
    fn new(content: &'a str) -> Self {
        let mut lines = content.split_inclusive('\n').enumerate();
        let mut offset = 0;
        let active = lines.any(|(_, line)| {
            let prefix = &content[..offset];
            offset += line.len();

            // A header inside a multiline flow collection or quoted scalar
            // can look like a root key. Its preceding YAML is incomplete.
            matches!(
                strip_yaml_comment(line.trim_start_matches('\u{feff}')).trim_end(),
                "dependencies:" | "'dependencies':" | "\"dependencies\":"
            ) && serde_yaml::from_str::<Value>(prefix).is_ok()
        });
        Self {
            lines,
            dependency_indent: None,
            active,
        }
    }

    fn next_item(&mut self, item: &str, in_pip: bool) -> (Option<usize>, &'a str, &'a str) {
        self.advance(item, in_pip)
            .map_or((None, "", ""), |(idx, line)| {
                (
                    Some(idx + 1),
                    line.trim_end(),
                    list_item_body(line).unwrap_or(""),
                )
            })
    }

    fn next_mapping_key(&mut self, key: &str) {
        self.advance(&format!("{key}:"), false);
    }

    fn advance(&mut self, item: &str, in_pip: bool) -> Option<(usize, &'a str)> {
        if !self.active {
            return None;
        }

        let found = self.lines.find(|(_, line)| {
            let trimmed = line.trim_start();
            !trimmed.is_empty() && !trimmed.starts_with('#')
        });
        if let Some((_, line)) = found {
            let indent = line.len() - line.trim_start().len();
            let dependency_indent = *self.dependency_indent.get_or_insert(indent);
            let same_sequence = if in_pip {
                indent > dependency_indent
            } else {
                indent == dependency_indent
            };
            if same_sequence && list_item_body(line) == Some(item) {
                return found;
            }
        }

        self.active = false;
        None
    }
}

/// The scalar text of a YAML list item line, with quotes and an inline comment
/// removed. `None` when the line is not a list item.
fn list_item_body(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    let rest = trimmed
        .strip_prefix("- ")
        .or_else(|| if trimmed == "-" { Some("") } else { None })?;

    let rest = strip_yaml_comment(rest).trim();
    let rest = rest
        .strip_prefix('"')
        .and_then(|r| r.strip_suffix('"'))
        .or_else(|| rest.strip_prefix('\'').and_then(|r| r.strip_suffix('\'')))
        .unwrap_or(rest);

    Some(rest)
}

/// YAML starts a comment at a `#` preceded by whitespace (or at line start).
fn strip_yaml_comment(s: &str) -> &str {
    let bytes = s.as_bytes();
    for (i, b) in bytes.iter().enumerate() {
        if *b == b'#' && (i == 0 || bytes[i - 1] == b' ' || bytes[i - 1] == b'\t') {
            return &s[..i];
        }
    }
    s
}

impl CondaParser {
    pub fn new() -> Self {
        Self
    }

    /// Parse one conda MatchSpec.
    ///
    /// The CLI skips these entries during resolution but displays their
    /// VersionSpec in the unchecked list. Library callers also receive the
    /// typed constraint through DependencyParser::parse.
    ///
    /// Conda's grammar is not pip's, and treating it as pip's is how a hard pin
    /// turned into "no constraint": the old code searched for `=` *after* the
    /// two-character operators had failed, so `numpy==1.24.0` hit the first `=`
    /// of `==`, built the nonsense string `"===1.24.0"`, failed to parse it,
    /// and fell through to `VersionSpec::Any`.
    ///
    /// What is modelled here:
    ///
    /// - `channel::name` and `channel/subdir::name` - the channel is stripped
    ///   from the name rather than being queried as part of it.
    /// - `name==1.24.0` - an exact pin, `Pinned`.
    /// - `name=1.24.0` - conda's `=` is a *prefix* match, but a prefix that is
    ///   already a full three-segment release can only match builds of that
    ///   one release, so it is `Pinned` too. A library caller that supplies an
    ///   update for this pin can write it back in the same `name=X.Y.Z` form.
    /// - `name=1.24` - a genuine prefix (fewer than three segments) maps to
    ///   `Wildcard` (`==1.24.*`). This preserves the prefix constraint for
    ///   callers that use the parsed spec to plan updates.
    /// - `>=`, `<=`, `!=`, `>`, `<` with the leftmost operator winning.
    /// - `name=1.24.0=py39h1234` (build string) and `name 1.24.0 py39_0`
    ///   (space-separated MatchSpec) - kept as `Complex`, which reports them
    ///   verbatim and refuses to rewrite them. The build string is part of the
    ///   constraint and `VersionSpec` has nowhere to put it, so any rewrite
    ///   would drop it.
    ///
    /// Every failure preserves the source text as `Complex`. The old code
    /// collapsed every failure to `Any`, which claims the file stated no
    /// constraint at all - a lie about the input, and a rewritable one.
    fn parse_conda_dependency(dep_str: &str) -> Option<(String, VersionSpec)> {
        let dep_str = strip_yaml_comment(dep_str).trim();
        if dep_str.is_empty() || dep_str.starts_with('#') {
            return None;
        }

        // Drop any `channel::` or `channel/subdir::` qualifier.
        let spec = match dep_str.rfind("::") {
            Some(idx) => dep_str[idx + 2..].trim(),
            None => dep_str,
        };
        if spec.is_empty() {
            return None;
        }

        // Space-separated MatchSpec: `numpy 1.24.0 py39_0`.
        if spec.split_whitespace().count() > 1 {
            let name = spec.split_whitespace().next()?.to_lowercase();
            return Some((name, VersionSpec::Complex(spec.to_string())));
        }

        // Bracketed MatchSpec: `numpy[version='>=1.24',build=py39*]`.
        if let Some(idx) = spec.find('[') {
            let name = spec[..idx].trim().to_lowercase();
            if name.is_empty() {
                return None;
            }
            return Some((name, VersionSpec::Complex(spec[idx..].to_string())));
        }

        let Some((op_idx, op)) = leftmost_operator(spec) else {
            return Some((spec.to_lowercase(), VersionSpec::Any));
        };

        let name = spec[..op_idx].trim().to_lowercase();
        if name.is_empty() {
            return None;
        }
        let rest = spec[op_idx + op.len()..].trim();
        if rest.is_empty() {
            return Some((name, VersionSpec::Complex(spec[op_idx..].to_string())));
        }

        let spec_text = &spec[op_idx..];

        let version_spec = match op {
            // `=` is a prefix match unless a build string follows.
            "=" => {
                if rest.contains('=') {
                    // `name=1.24.0=py39h1234`
                    VersionSpec::Complex(spec_text.to_string())
                } else if rest.contains('*') {
                    parse_or_complex(&format!("=={rest}"), spec_text)
                } else if is_full_release(rest) {
                    // `name=1.24.0`: a prefix on a complete release is a pin.
                    parse_or_complex(&format!("=={rest}"), spec_text)
                } else {
                    // Keep wildcard matching semantics. The unchecked Conda
                    // listing in pcu's CLI formats VersionSpec directly, so
                    // preserving MatchSpec spelling there needs a display change.
                    parse_or_complex(&format!("=={rest}.*"), spec_text)
                }
            }
            _ => parse_or_complex(&format!("{op}{rest}"), spec_text),
        };

        Some((name, version_spec))
    }
}

/// True for `X.Y.Z` (three or more purely numeric segments): a version that a
/// conda `=` prefix can only match by build string, never by a later release.
fn is_full_release(version: &str) -> bool {
    let segments: Vec<&str> = version.split('.').collect();
    segments.len() >= 3
        && segments
            .iter()
            .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
}

/// Parse `s`, or keep `raw` verbatim as a non-rewritable `Complex`.
fn parse_or_complex(s: &str, raw: &str) -> VersionSpec {
    VersionSpec::parse(s).unwrap_or_else(|_| VersionSpec::Complex(raw.to_string()))
}

/// The leftmost version operator in a MatchSpec, preferring the longer operator
/// at the same position so `==` is never read as `=`.
fn leftmost_operator(spec: &str) -> Option<(usize, &'static str)> {
    const OPERATORS: [&str; 7] = ["==", ">=", "<=", "!=", ">", "<", "="];

    let mut best: Option<(usize, &'static str)> = None;
    for op in OPERATORS {
        let Some(idx) = spec.find(op) else {
            continue;
        };
        let better = match best {
            None => true,
            Some((best_idx, best_op)) => {
                idx < best_idx || (idx == best_idx && op.len() > best_op.len())
            }
        };
        if better {
            best = Some((idx, op));
        }
    }
    best
}

impl CondaParser {
    pub fn parse_all(&self, path: &Path) -> Result<ParsedDeclarations<Dependency>> {
        let source = ManifestFile::read(path)?;
        let content = source.text.as_str();

        let yaml: Value = serde_yaml::from_str(content)
            .context(format!("Failed to parse YAML: {}", path.display()))?;

        let mut dependencies = Vec::new();
        let mut unchecked = Vec::new();
        let mut cursor = YamlCursor::new(content);

        if let Some(deps) = yaml.get("dependencies").and_then(|v| v.as_sequence()) {
            for (index, dep) in deps.iter().enumerate() {
                if let Some(dep_str) = dep.as_str() {
                    let (line_number, original_line, body) = cursor.next_item(dep_str, false);
                    if let Some((name, version_spec)) = Self::parse_conda_dependency(dep_str) {
                        let location = leftmost_operator(body.rsplit("::").next().unwrap_or(body))
                            .and_then(|(offset, operator)| {
                                let unqualified = body.rsplit("::").next()?;
                                let spec = unqualified.get(offset..)?.trim_end();
                                let span = substring_span(content, spec)?;
                                let location = source.locate(span, RequirementSyntax::Python)?;
                                if operator != "=" {
                                    return Some(location);
                                }
                                let prefix = if matches!(version_spec, VersionSpec::Wildcard { .. })
                                    && !spec.ends_with(".*")
                                {
                                    CondaPrefix::ImplicitWildcard
                                } else {
                                    CondaPrefix::Explicit
                                };
                                Some(location.with_conda_prefix(prefix))
                            });
                        dependencies.push(Dependency {
                            name,
                            version_spec,
                            source_file: path.to_path_buf(),
                            line_number,
                            original_line: original_line.to_string(),
                            location,
                            manifest_key: None,
                            source: Source::Conda,
                            section: Some("dependencies".to_string()),
                        });
                    } else {
                        unchecked.push(Unchecked::new(
                            path,
                            "dependencies",
                            &format!("dependencies[{index}]"),
                            dep_str,
                            UncheckedClass::InvalidDeclaration,
                            "could not parse Conda MatchSpec",
                        ));
                    }
                } else if let Some(pip_section) = dep.as_mapping()
                    && let Some(pip_deps) = pip_section.get("pip").and_then(|v| v.as_sequence())
                {
                    cursor.next_mapping_key("pip");
                    let mut indexes = IndexOptions::default();
                    for declaration in pip_deps.iter().filter_map(serde_yaml::Value::as_str) {
                        indexes.observe(strip_yaml_comment(declaration).trim());
                    }
                    let pip_source = indexes.source();
                    for (pip_index, pip_dep) in pip_deps.iter().enumerate() {
                        let key = format!("dependencies[{index}].pip[{pip_index}]");
                        if let Some(pip_dep_str) = pip_dep.as_str() {
                            let (line_number, original_line, body) =
                                cursor.next_item(pip_dep_str, true);
                            let requirement = strip_yaml_comment(pip_dep_str).trim();
                            let parsed = if pep508::is_editable(requirement) {
                                Err((UncheckedClass::UnsupportedSource, "editable install"))
                            } else if requirement.is_empty() || requirement.starts_with('-') {
                                continue;
                            } else {
                                pep508::parse_declaration(requirement)
                            };
                            match parsed {
                                Ok((req, package_source)) => {
                                    let location = req.specifier_span.clone().and_then(|span| {
                                        let base =
                                            substring_span(content, strip_yaml_comment(body))?
                                                .start;
                                        source.locate(
                                            base + span.start..base + span.end,
                                            RequirementSyntax::Python,
                                        )
                                    });
                                    dependencies.push(Dependency {
                                        name: req.normalized_name(),
                                        version_spec: req.version_spec(),
                                        source_file: path.to_path_buf(),
                                        line_number,
                                        original_line: original_line.to_string(),
                                        location,
                                        manifest_key: None,
                                        source: if package_source == Source::PyPi {
                                            pip_source.clone()
                                        } else {
                                            package_source
                                        },
                                        section: Some("dependencies.pip".to_string()),
                                    });
                                }
                                Err((class, reason)) => unchecked.push(Unchecked::new(
                                    path,
                                    "dependencies.pip",
                                    &key,
                                    requirement,
                                    class,
                                    reason,
                                )),
                            }
                        } else {
                            cursor.active = false;
                            unchecked.push(Unchecked::new(
                                path,
                                "dependencies.pip",
                                &key,
                                serde_yaml::to_string(pip_dep).unwrap_or_default().trim(),
                                UncheckedClass::InvalidDeclaration,
                                "expected a pip requirement string",
                            ));
                        }
                    }
                } else {
                    cursor.active = false;
                    unchecked.push(Unchecked::new(
                        path,
                        "dependencies",
                        &format!("dependencies[{index}]"),
                        serde_yaml::to_string(dep).unwrap_or_default().trim(),
                        UncheckedClass::InvalidDeclaration,
                        "expected a Conda MatchSpec or pip list",
                    ));
                }
            }
        }

        Ok((dependencies, unchecked))
    }
}

impl DependencyParser for CondaParser {
    fn parse(&self, path: &Path) -> Result<Vec<Dependency>> {
        Ok(self.parse_all(path)?.0)
    }

    fn can_parse(&self, path: &Path) -> bool {
        path.file_name()
            .and_then(|n| n.to_str())
            .map(|n| n == "environment.yml" || n == "environment.yaml")
            .unwrap_or(false)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::path::PathBuf;
    use tempfile::NamedTempFile;

    #[test]
    fn test_can_parse() {
        let parser = CondaParser::new();
        assert!(parser.can_parse(&PathBuf::from("environment.yml")));
        assert!(parser.can_parse(&PathBuf::from("environment.yaml")));
        assert!(!parser.can_parse(&PathBuf::from("requirements.txt")));
        assert!(!parser.can_parse(&PathBuf::from("pyproject.toml")));
    }

    #[test]
    fn test_parse_conda_dependency() {
        let (name, spec) = CondaParser::parse_conda_dependency("numpy").unwrap();
        assert_eq!(name, "numpy");
        assert!(matches!(spec, VersionSpec::Any));

        // Conda `=` on a full release can only ever match that release: a pin,
        // and one the updater knows how to write back as `numpy=1.26.0`.
        let (name, spec) = CondaParser::parse_conda_dependency("numpy=1.24.0").unwrap();
        assert_eq!(name, "numpy");
        assert!(matches!(spec, VersionSpec::Pinned(_)));

        // Conda `=` on a partial version is a prefix match: a wildcard, not a
        // pin, so `-u` never narrows it to an exact version.
        let (name, spec) = CondaParser::parse_conda_dependency("numpy=1.24").unwrap();
        assert_eq!(name, "numpy");
        assert!(matches!(spec, VersionSpec::Wildcard { .. }));

        let (name, spec) = CondaParser::parse_conda_dependency("numpy>=1.24.0").unwrap();
        assert_eq!(name, "numpy");
        assert!(matches!(spec, VersionSpec::Minimum(_)));

        let (name, spec) = CondaParser::parse_conda_dependency("python=3.9.*").unwrap();
        assert_eq!(name, "python");
        assert!(matches!(spec, VersionSpec::Wildcard { .. }));
    }

    /// A hard pin reported as
    /// "no constraint".
    #[test]
    fn test_double_equals_is_a_pin_not_any() {
        let (name, spec) = CondaParser::parse_conda_dependency("numpy==1.24.0").unwrap();
        assert_eq!(name, "numpy");
        assert!(matches!(spec, VersionSpec::Pinned(_)));
    }

    /// The channel qualifier is not part of the package name.
    #[test]
    fn test_channel_qualifier_is_stripped() {
        let (name, spec) = CondaParser::parse_conda_dependency("conda-forge::numpy=1.24").unwrap();
        assert_eq!(name, "numpy");
        assert!(matches!(spec, VersionSpec::Wildcard { .. }));

        let (name, _) =
            CondaParser::parse_conda_dependency("conda-forge/linux-64::numpy>=1.24").unwrap();
        assert_eq!(name, "numpy");
    }

    /// A build string is part of the constraint and cannot be dropped,
    /// so the spec stays verbatim and non-rewritable.
    #[test]
    fn test_build_strings_are_preserved_not_rewritable() {
        let (name, spec) = CondaParser::parse_conda_dependency("numpy=1.24.0=py39h1234").unwrap();
        assert_eq!(name, "numpy");
        assert!(matches!(spec, VersionSpec::Complex(_)));
        assert!(!spec.is_rewritable());
    }

    /// Space-separated MatchSpec used to make the whole string the
    /// package name.
    #[test]
    fn test_space_separated_matchspec() {
        let (name, spec) = CondaParser::parse_conda_dependency("numpy 1.24.0 py39_0").unwrap();
        assert_eq!(name, "numpy");
        assert!(matches!(spec, VersionSpec::Complex(_)));
    }

    #[test]
    fn test_parse_pip_dependency() {
        let req = pep508::parse_declaration("requests").unwrap().0;
        let name = req.normalized_name();
        let spec = req.version_spec();
        assert_eq!(name, "requests");
        assert!(matches!(spec, VersionSpec::Any));

        let req = pep508::parse_declaration("requests==2.28.0").unwrap().0;
        let name = req.normalized_name();
        let spec = req.version_spec();
        assert_eq!(name, "requests");
        assert!(matches!(spec, VersionSpec::Pinned(_)));

        let req = pep508::parse_declaration("numpy>=1.24.0,<2.0.0").unwrap().0;
        let name = req.normalized_name();
        let spec = req.version_spec();
        assert_eq!(name, "numpy");
        assert!(matches!(spec, VersionSpec::Range { .. }));

        let req = pep508::parse_declaration("flask~=2.0.0").unwrap().0;
        let name = req.normalized_name();
        let spec = req.version_spec();
        assert_eq!(name, "flask");
        assert!(matches!(spec, VersionSpec::Compatible(_)));
    }

    /// Pip-section names must normalize like every other pip source.
    #[test]
    fn test_pip_names_are_normalized() {
        let req = pep508::parse_declaration("typing_extensions>=4.0")
            .unwrap()
            .0;
        let name = req.normalized_name();
        assert_eq!(name, "typing-extensions");
    }

    /// A reversed range keeps its name, via the shared PEP 508 parser: an
    /// operator-list scan would have named this package `django<3.0,`.
    #[test]
    fn test_pip_reversed_range_keeps_the_name() {
        let req = pep508::parse_declaration("pkg<3.0,>=2.0").unwrap().0;
        let name = req.normalized_name();
        assert_eq!(name, "pkg");
    }

    #[test]
    fn test_parse_environment_yml() {
        let yaml_content = r#"
name: myenv
channels:
  - conda-forge
  - defaults
dependencies:
  - python=3.9.*
  - numpy=1.24.0
  - pandas>=1.5.0
  - scikit-learn
  - pip:
    - requests==2.28.0
    - flask>=2.0.0,<3.0.0
    - django
"#;

        let mut temp_file = NamedTempFile::new().unwrap();
        write!(temp_file, "{yaml_content}").unwrap();
        let path = temp_file.path().to_path_buf();

        let parser = CondaParser::new();
        let dependencies = parser.parse(&path).unwrap();

        assert_eq!(dependencies.len(), 7);

        let python_dep = dependencies.iter().find(|d| d.name == "python").unwrap();
        assert!(matches!(
            python_dep.version_spec,
            VersionSpec::Wildcard { .. }
        ));

        let numpy_dep = dependencies.iter().find(|d| d.name == "numpy").unwrap();
        assert!(matches!(numpy_dep.version_spec, VersionSpec::Pinned(_)));

        let pandas_dep = dependencies.iter().find(|d| d.name == "pandas").unwrap();
        assert!(matches!(pandas_dep.version_spec, VersionSpec::Minimum(_)));

        let sklearn_dep = dependencies
            .iter()
            .find(|d| d.name == "scikit-learn")
            .unwrap();
        assert!(matches!(sklearn_dep.version_spec, VersionSpec::Any));

        let requests_dep = dependencies.iter().find(|d| d.name == "requests").unwrap();
        assert!(matches!(requests_dep.version_spec, VersionSpec::Pinned(_)));

        let flask_dep = dependencies.iter().find(|d| d.name == "flask").unwrap();
        assert!(matches!(flask_dep.version_spec, VersionSpec::Range { .. }));

        let django_dep = dependencies.iter().find(|d| d.name == "django").unwrap();
        assert!(matches!(django_dep.version_spec, VersionSpec::Any));
    }

    /// A channel and a dependency can have identical list item text.
    #[test]
    fn test_line_numbers_are_real_file_lines() {
        let yaml_content = r#"name: myenv
channels:
  - conda-forge
  - defaults
  - pytorch
dependencies:
  - pytorch
  - python=3.9.*
  - numpy=1.24.0
  - pip:
    - requests==2.28.0
    - flask>=2.0.0
"#;

        let mut temp_file = NamedTempFile::new().unwrap();
        write!(temp_file, "{yaml_content}").unwrap();
        let path = temp_file.path().to_path_buf();

        let parser = CondaParser::new();
        let dependencies = parser.parse(&path).unwrap();

        let by_name = |n: &str| {
            dependencies
                .iter()
                .find(|d| d.name == n)
                .unwrap()
                .line_number
        };

        assert_eq!(by_name("pytorch"), Some(7));
        assert_eq!(by_name("python"), Some(8));
        assert_eq!(by_name("numpy"), Some(9));
        assert_eq!(by_name("requests"), Some(11));
        assert_eq!(by_name("flask"), Some(12));

        // And the channel entries are not mistaken for dependencies.
        assert!(!dependencies.iter().any(|d| d.name == "conda-forge"));
    }

    #[test]
    fn flow_dependencies_do_not_borrow_channel_lines() {
        let mut file = NamedTempFile::new().unwrap();
        write!(file, "dependencies: [pytorch]\nchannels:\n  - pytorch\n").unwrap();

        let dependencies = CondaParser::new().parse(file.path()).unwrap();
        assert_eq!(dependencies.len(), 1);
        assert_eq!(dependencies[0].name, "pytorch");
        assert_eq!(dependencies[0].line_number, None);
    }

    #[test]
    fn test_parse_environment_yaml() {
        let yaml_content = r#"
dependencies:
  - numpy=1.24.0
"#;

        let dir = tempfile::TempDir::new().unwrap();
        let yaml_path = dir.path().join("environment.yaml");
        std::fs::write(&yaml_path, yaml_content).unwrap();

        let parser = CondaParser::new();
        assert!(parser.can_parse(&yaml_path));

        let dependencies = parser.parse(&yaml_path).unwrap();
        assert_eq!(dependencies.len(), 1);
        assert_eq!(dependencies[0].name, "numpy");
        assert_eq!(dependencies[0].line_number, Some(3));
    }

    #[test]
    fn reports_unchecked_pip_and_conda_entries() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = dir.path().join("environment.yml");
        fs::write(
            &path,
            "dependencies:\n  - numpy\n  - 7\n  - pip:\n    - requests>=2\n    - '-e ./local'\n    - 'bad requirement'\n",
        )
        .unwrap();
        let (dependencies, unchecked) = CondaParser::new().parse_all(&path).unwrap();
        assert_eq!(dependencies.len(), 2);
        assert_eq!(unchecked.len(), 3);
        assert_eq!(unchecked[0].class, UncheckedClass::InvalidDeclaration);
        assert_eq!(unchecked[1].class, UncheckedClass::UnsupportedSource);
        assert_eq!(unchecked[1].section, "dependencies.pip");
        assert_eq!(unchecked[2].class, UncheckedClass::InvalidDeclaration);
    }

    #[test]
    fn test_empty_dependencies() {
        let yaml_content = r#"
name: myenv
dependencies: []
"#;

        let mut temp_file = NamedTempFile::new().unwrap();
        write!(temp_file, "{yaml_content}").unwrap();
        let path = temp_file.path().to_path_buf();

        let parser = CondaParser::new();
        let dependencies = parser.parse(&path).unwrap();

        assert_eq!(dependencies.len(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_outside_the_project_is_checked_but_not_writable() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let project = dir.path().join("project");
        fs::create_dir(&project).unwrap();
        fs::write(
            dir.path().join("shared.yml"),
            "dependencies:\n  - numpy>=1.0\n  - pip:\n    - requests>=2\n",
        )
        .unwrap();
        let link = project.join("environment.yml");
        std::os::unix::fs::symlink("../shared.yml", &link).unwrap();

        let (dependencies, unchecked) = CondaParser::new().parse_all(&link).unwrap();
        assert!(unchecked.is_empty());
        assert_eq!(dependencies.len(), 2);
        for dependency in &dependencies {
            assert!(!dependency.location.as_ref().unwrap().is_writable());
            assert_eq!(
                dependency.declaration_blocker(),
                Some(check_updates_core::types::UpdateBlocker::OutsideProject)
            );
        }
    }
}
