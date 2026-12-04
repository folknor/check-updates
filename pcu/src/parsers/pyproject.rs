use super::pep508;
use super::{Dependency, DependencyParser};
use anyhow::{Context, Result};
use check_updates_core::VersionSpec;
use check_updates_core::manifest::{ManifestSource, toml_string_span};
use check_updates_core::types::Source;
use check_updates_core::unchecked::{ParsedDeclarations, Unchecked, UncheckedClass};
use check_updates_core::version::RequirementSyntax;
use std::fs;
use std::path::Path;
use toml_edit::{Array, Document, Item, TableLike};

/// Parser for pyproject.toml files (PEP 621, Poetry, PDM, uv).
#[derive(Default)]
pub struct PyProjectParser;

impl PyProjectParser {
    pub fn new() -> Self {
        Self
    }
}

struct Manifest<'a> {
    path: &'a Path,
    text: &'a str,
    source: Option<ManifestSource>,
    dependencies: Vec<Dependency>,
    unchecked: Vec<Unchecked>,
    uv_sources: Option<&'a dyn TableLike>,
    uv_indexes_configured: bool,
    poetry_alternate_indexes: bool,
    poetry_dependencies: Option<&'a dyn TableLike>,
}

impl Manifest<'_> {
    fn parse_array(&mut self, array: &Array, section: &str) {
        for (index, value) in array.iter().enumerate() {
            if section.starts_with("dependency-groups.")
                && value.as_inline_table().is_some_and(|item| {
                    item.len() == 1
                        && item
                            .get("include-group")
                            .and_then(toml_edit::Value::as_str)
                            .is_some()
                })
            {
                // The referenced group is parsed independently below.
                continue;
            }
            let requirement = value.as_str();
            let parsed = requirement.map_or(
                Err((
                    UncheckedClass::InvalidDeclaration,
                    "expected a requirement string",
                )),
                pep508::parse_declaration,
            );
            let (req, mut package_source) = match parsed {
                Ok(declaration) => declaration,
                Err((class, reason)) => {
                    self.unchecked.push(Unchecked::new(
                        self.path,
                        section,
                        &format!("{section}[{index}]"),
                        requirement
                            .map_or_else(|| value.to_string().trim().to_string(), str::to_string),
                        class,
                        reason,
                    ));
                    continue;
                }
            };
            let name = req.normalized_name();
            if package_source == Source::PyPi {
                package_source = self.index_source(&name, section);
            }

            let literal = value
                .span()
                .and_then(|span| toml_string_span(self.text, span));
            let location = literal
                .and_then(|literal| {
                    let span = req.specifier_span.clone()?;
                    if !self.text[literal.clone()].starts_with(requirement?.get(..span.end)?) {
                        return None;
                    }
                    self.source.as_ref()?.locate(
                        literal.start + span.start..literal.start + span.end,
                        RequirementSyntax::Python,
                    )
                })
                .or_else(|| self.source.as_ref()?.identify(value.span()?));
            self.dependencies.push(Dependency {
                name,
                version_spec: req.version_spec(),
                source_file: self.path.to_path_buf(),
                line_number: value.span().map(|span| self.line_at(span.start)),
                location,
                original_line: requirement.unwrap_or_default().to_string(),
                manifest_key: None,
                source: package_source,
                section: Some(section.to_string()),
            });
        }
    }

    /// The parser's input is this file. User or system `uv.toml` and `UV_*`
    /// variables in pcu's own environment are deliberately not read: they do
    /// not say which configuration resolved the project, and seeding the
    /// source from them would also skip a lock that records the registry each
    /// pin came from.
    fn index_source(&self, name: &str, section: &str) -> Source {
        if let Some((_, value)) = self.uv_sources.and_then(|sources| {
            sources
                .iter()
                .find(|(key, _)| pep508::normalize_name(key) == name)
        }) {
            if let Some(table) = value.as_table_like()
                && table.get("marker").is_none()
            {
                return if table.contains_key("index") {
                    Source::AlternateRegistry
                } else {
                    Source::Direct
                };
            }
            // A source list or a marker can route this requirement differently
            // across environments. A public query would be speculative.
            return Source::AmbiguousRegistry;
        }

        if self.uv_indexes_configured {
            return Source::AmbiguousRegistry;
        }

        if section != "build-system.requires" {
            // Poetry can use tool.poetry.dependencies to supply the source for
            // a dependency also published through project.dependencies.
            if let Some((_, value)) = self.poetry_dependencies.and_then(|deps| {
                deps.iter()
                    .find(|(key, _)| pep508::normalize_name(key) == name)
            }) {
                return self.poetry_source(value);
            }
            if self.poetry_alternate_indexes {
                return Source::AmbiguousRegistry;
            }
        }
        Source::PyPi
    }

    fn poetry_source(&self, value: &Item) -> Source {
        if value.as_array().is_some() {
            // A constraint list can choose a different source per marker.
            return Source::AmbiguousRegistry;
        }
        if let Some(table) = value.as_table_like() {
            if ["path", "git", "url"]
                .into_iter()
                .any(|key| table.contains_key(key))
            {
                return Source::Direct;
            }
            if let Some(source) = table.get("source") {
                return if source
                    .as_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case("pypi"))
                {
                    Source::PyPi
                } else {
                    Source::AlternateRegistry
                };
            }
        }
        if self.poetry_alternate_indexes {
            Source::AmbiguousRegistry
        } else {
            Source::PyPi
        }
    }

    fn parse_groups(&mut self, groups: &dyn TableLike, section: &str) {
        for (group, value) in groups.iter() {
            if let Some(array) = value.as_array() {
                self.parse_array(array, &format!("{section}.{group}"));
            }
        }
    }

    fn parse_poetry(&mut self, table: &dyn TableLike, section: &str) {
        for (name, value) in table.iter() {
            if name == "python" {
                continue;
            }

            let source = self.poetry_source(value);
            let version = match value.as_table_like() {
                Some(table) => table.get("version"),
                None => Some(value),
            };
            let requirement = match version.and_then(Item::as_str) {
                Some(requirement) => requirement,
                None if source == Source::Direct || source == Source::AlternateRegistry => "",
                None if value.as_array().is_some() => {
                    self.unchecked.push(Unchecked::new(
                        self.path,
                        section,
                        name,
                        value.to_string().trim(),
                        UncheckedClass::AmbiguousRegistry,
                        "Poetry constraint list can select different sources",
                    ));
                    continue;
                }
                None => {
                    self.unchecked.push(Unchecked::new(
                        self.path,
                        section,
                        name,
                        value.to_string().trim(),
                        UncheckedClass::InvalidDeclaration,
                        "expected a Poetry version string",
                    ));
                    continue;
                }
            };

            let version_spec = if requirement.trim().is_empty() {
                VersionSpec::Any
            } else {
                VersionSpec::parse(requirement)
                    .unwrap_or_else(|_| VersionSpec::Complex(requirement.to_string()))
            };
            let location = version
                .and_then(Item::span)
                .and_then(|span| toml_string_span(self.text, span))
                .and_then(|span| {
                    self.source
                        .as_ref()?
                        .locate(span, RequirementSyntax::Python)
                })
                .map(|location| {
                    if requirement.trim_start().starts_with("==") {
                        location
                    } else {
                        location.with_poetry_spelling()
                    }
                })
                .or_else(|| self.source.as_ref()?.identify(value.span()?));

            self.dependencies.push(Dependency {
                name: pep508::normalize_name(name),
                version_spec,
                source_file: self.path.to_path_buf(),
                line_number: table
                    .key(name)
                    .and_then(toml_edit::Key::span)
                    .or_else(|| value.span())
                    .map(|span| self.line_at(span.start)),
                location,
                original_line: value.to_string().trim().to_string(),
                manifest_key: None,
                source,
                section: Some(section.to_string()),
            });
        }
    }

    fn line_at(&self, offset: usize) -> usize {
        self.text[..offset].matches('\n').count() + 1
    }
}

fn item_at<'a>(mut item: &'a Item, path: &[&str]) -> Option<&'a Item> {
    for segment in path {
        item = item.as_table_like()?.get(segment)?;
    }
    Some(item)
}

impl PyProjectParser {
    pub fn parse_all(&self, path: &Path) -> Result<ParsedDeclarations<Dependency>> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read file: {}", path.display()))?;
        let document = Document::parse(content)
            .with_context(|| format!("Failed to parse TOML: {}", path.display()))?;
        let root = document.as_item();
        let mut manifest = Manifest {
            path,
            text: document.raw(),
            source: ManifestSource::new(path, document.raw()),
            dependencies: Vec::new(),
            unchecked: Vec::new(),
            uv_sources: item_at(root, &["tool", "uv", "sources"]).and_then(Item::as_table_like),
            uv_indexes_configured: item_at(root, &["tool", "uv", "index"]).is_some_and(|item| {
                item.as_array_of_tables().is_none_or(|indexes| {
                    indexes.iter().any(|index| {
                        !index
                            .get("explicit")
                            .and_then(Item::as_bool)
                            .unwrap_or(false)
                            && !index
                                .get("url")
                                .and_then(Item::as_str)
                                .is_some_and(super::is_pypi_index)
                    })
                })
            }) || ["index-url", "extra-index-url", "find-links", "no-index"]
                .into_iter()
                .any(|key| item_at(root, &["tool", "uv", key]).is_some()),
            poetry_dependencies: item_at(root, &["tool", "poetry", "dependencies"])
                .and_then(Item::as_table_like),
            poetry_alternate_indexes: item_at(root, &["tool", "poetry", "source"])
                .and_then(Item::as_array_of_tables)
                .is_some_and(|sources| {
                    sources.iter().any(|source| {
                        matches!(
                            source.get("priority").and_then(Item::as_str),
                            None | Some("default" | "primary" | "supplemental")
                        ) && !source
                            .get("name")
                            .and_then(Item::as_str)
                            .is_some_and(|name| name.eq_ignore_ascii_case("pypi"))
                    })
                }),
        };

        for (path, groups) in [
            (&["project", "dependencies"][..], false),
            (&["project", "optional-dependencies"], true),
            (&["build-system", "requires"], false),
        ] {
            if let Some(item) = item_at(root, path) {
                if groups {
                    if let Some(table) = item.as_table_like() {
                        manifest.parse_groups(table, &path.join("."));
                    }
                } else if let Some(array) = item.as_array() {
                    manifest.parse_array(array, &path.join("."));
                }
            }
        }

        for key in ["dependencies", "dev-dependencies"] {
            if let Some(table) =
                item_at(root, &["tool", "poetry", key]).and_then(Item::as_table_like)
            {
                manifest.parse_poetry(table, &format!("tool.poetry.{key}"));
            }
        }
        if let Some(groups) =
            item_at(root, &["tool", "poetry", "group"]).and_then(Item::as_table_like)
        {
            for (group, item) in groups.iter() {
                if let Some(table) = item_at(item, &["dependencies"]).and_then(Item::as_table_like)
                {
                    manifest
                        .parse_poetry(table, &format!("tool.poetry.group.{group}.dependencies"));
                }
            }
        }

        for path in [
            &["tool", "pdm", "dependencies"][..],
            &["tool", "pdm", "dev-dependencies"],
            &["tool", "uv", "dev-dependencies"],
            &["dependency-groups"],
        ] {
            let Some(item) = item_at(root, path) else {
                continue;
            };
            if path != ["tool", "pdm", "dev-dependencies"]
                && let Some(array) = item.as_array()
            {
                manifest.parse_array(array, &path.join("."));
            }
            if path != ["tool", "pdm", "dependencies"]
                && let Some(table) = item.as_table_like()
            {
                manifest.parse_groups(table, &path.join("."));
            }
        }

        Ok((manifest.dependencies, manifest.unchecked))
    }
}

impl DependencyParser for PyProjectParser {
    fn parse(&self, path: &Path) -> Result<Vec<Dependency>> {
        Ok(self.parse_all(path)?.0)
    }

    fn can_parse(&self, path: &Path) -> bool {
        path.file_name()
            .is_some_and(|name| name == "pyproject.toml")
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;
    use tempfile::NamedTempFile;

    fn parse_str(content: &str) -> Vec<Dependency> {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(content.as_bytes()).unwrap();
        let path = PathBuf::from(file.path());
        PyProjectParser::new().parse(&path).unwrap()
    }

    #[test]
    fn test_can_parse() {
        let parser = PyProjectParser::new();
        assert!(parser.can_parse(&PathBuf::from("pyproject.toml")));
        assert!(parser.can_parse(&PathBuf::from("/path/to/pyproject.toml")));
        assert!(!parser.can_parse(&PathBuf::from("requirements.txt")));
    }

    #[test]
    fn test_parse_pep621_dependencies() {
        let deps = parse_str(
            r#"
[project]
name = "myproject"
dependencies = [
    "requests>=2.28.0",
    "numpy==1.24.0",
    "flask~=2.0.0",
]

[project.optional-dependencies]
dev = [
    "pytest>=7.0.0",
    "black>=22.0.0",
]
"#,
        );

        assert_eq!(deps.len(), 5);
        assert!(deps.iter().any(|d| d.name == "requests"));
        assert!(deps.iter().any(|d| d.name == "numpy"));
        assert!(deps.iter().any(|d| d.name == "flask"));
        assert!(deps.iter().any(|d| d.name == "pytest"));
        assert!(deps.iter().any(|d| d.name == "black"));

        // Sections survive (they are what scopes a rewrite).
        let requests = deps.iter().find(|d| d.name == "requests").unwrap();
        assert_eq!(requests.section.as_deref(), Some("project.dependencies"));
        let pytest = deps.iter().find(|d| d.name == "pytest").unwrap();
        assert_eq!(
            pytest.section.as_deref(),
            Some("project.optional-dependencies.dev")
        );
    }

    #[test]
    fn test_parse_poetry_dependencies() {
        let deps = parse_str(
            r#"
[tool.poetry]
name = "myproject"

[tool.poetry.dependencies]
python = "^3.8"
requests = "^2.28.0"
numpy = "1.24.0"

[tool.poetry.group.dev.dependencies]
pytest = "^7.0.0"
black = {version = "^22.0.0", optional = true}
"#,
        );

        assert!(!deps.iter().any(|d| d.name == "python"));
        assert!(deps.iter().any(|d| d.name == "requests"));
        assert!(deps.iter().any(|d| d.name == "numpy"));
        assert!(deps.iter().any(|d| d.name == "pytest"));
        assert!(deps.iter().any(|d| d.name == "black"));

        let requests_dep = deps.iter().find(|d| d.name == "requests").unwrap();
        assert!(matches!(requests_dep.version_spec, VersionSpec::Caret(_)));
        assert_eq!(
            requests_dep.section.as_deref(),
            Some("tool.poetry.dependencies")
        );
        assert_eq!(requests_dep.line_number, Some(7));

        let pytest_dep = deps.iter().find(|d| d.name == "pytest").unwrap();
        assert_eq!(pytest_dep.line_number, Some(11));
        assert_eq!(
            pytest_dep.section.as_deref(),
            Some("tool.poetry.group.dev.dependencies")
        );
    }

    #[test]
    fn test_parse_pdm_dependencies() {
        let deps = parse_str(
            r#"
[project]
name = "myproject"
dependencies = [
    "requests>=2.28.0",
    "numpy==1.24.0",
]

[tool.pdm.dev-dependencies]
test = [
    "pytest>=7.0.0",
]
"#,
        );

        assert!(deps.iter().any(|d| d.name == "requests"));
        assert!(deps.iter().any(|d| d.name == "numpy"));
        assert!(deps.iter().any(|d| d.name == "pytest"));
    }

    /// `[tool.uv] dev-dependencies` used to be read by nothing at all
    /// while the CLI announced "uv" as the manager.
    #[test]
    fn test_parse_uv_dev_dependencies() {
        let deps = parse_str(
            r#"
[project]
name = "myproject"
dependencies = ["requests>=2.28.0"]

[tool.uv]
dev-dependencies = [
    "pytest>=7.0.0",
    "ruff>=0.1.0",
]
"#,
        );

        let pytest = deps.iter().find(|d| d.name == "pytest").unwrap();
        assert_eq!(pytest.section.as_deref(), Some("tool.uv.dev-dependencies"));
        assert!(deps.iter().any(|d| d.name == "ruff"));
    }

    /// PEP 518 build requirements were never read.
    #[test]
    fn test_parse_build_system_requires() {
        let deps = parse_str(
            r#"
[build-system]
requires = ["setuptools>=68.0.0", "wheel"]
build-backend = "setuptools.build_meta"
"#,
        );

        let setuptools = deps.iter().find(|d| d.name == "setuptools").unwrap();
        assert_eq!(setuptools.section.as_deref(), Some("build-system.requires"));
        assert!(matches!(setuptools.version_spec, VersionSpec::Minimum(_)));
        assert_eq!(setuptools.line_number, Some(3));
    }

    /// The constraint used to be thrown away along with the extras.
    #[test]
    fn test_parse_dependency_with_extras_keeps_the_spec() {
        let deps = parse_str(
            r#"
[project]
dependencies = [
    "requests[security]>=2.28.0",
]
"#,
        );

        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].name, "requests");
        assert!(matches!(deps[0].version_spec, VersionSpec::Minimum(_)));
        assert!(deps[0].version_spec.is_rewritable());
    }

    /// An operator-list scan names this `django<3.0,`.
    #[test]
    fn test_reversed_range_does_not_corrupt_the_name() {
        let deps = parse_str(
            r#"
[project]
dependencies = [
    "django<3.0,>=2.0",
]
"#,
        );

        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].name, "django");
    }

    #[test]
    fn test_same_spec_declarations_keep_their_own_lines() {
        let deps = parse_str(
            r#"[project]
dependencies = [
    "uvicorn>=0.20",
    "uvicorn[standard]>=0.20",
    "uvicorn>=0.20; python_version < '3.12'",
    "uvicorn>=0.20; python_version >= '3.12'",
    "uvicorn>=0.20",
]
"#,
        );

        let lines: Vec<_> = deps.iter().map(|dep| dep.line_number).collect();
        assert_eq!(lines, [Some(3), Some(4), Some(5), Some(6), Some(7)]);
        for dep in deps {
            assert_eq!(dep.name, "uvicorn");
            assert_eq!(dep.section.as_deref(), Some("project.dependencies"));
            assert!(matches!(dep.version_spec, VersionSpec::Minimum(_)));
        }
    }

    #[test]
    fn test_parse_dependency_with_markers() {
        let deps = parse_str(
            r#"
[project]
dependencies = [
    "requests>=2.28.0; python_version >= '3.8'",
]
"#,
        );

        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].name, "requests");
        assert!(matches!(deps[0].version_spec, VersionSpec::Minimum(_)));
    }

    /// The same package in two sections carries two deliberately
    /// different constraints. Both are kept, each pointing at its own line.
    #[test]
    fn test_sections_are_not_collapsed_by_name() {
        let deps = parse_str(
            r#"
[project]
dependencies = [
    "requests>=2.28.0",
]

[project.optional-dependencies]
dev = [
    "requests>=2.30.0",
]
"#,
        );

        let requests: Vec<_> = deps.iter().filter(|d| d.name == "requests").collect();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].line_number, Some(4));
        assert_eq!(requests[1].line_number, Some(9));
    }

    /// The locator must not match a comment, nor a longer package name
    /// that contains the one we are looking for, nor the project's own `name`
    /// key, and must never fall back to line 1.
    #[test]
    fn test_locator_does_not_match_comments_or_prefixes() {
        let deps = parse_str(
            r#"
[tool.poetry]
name = "requests"

[tool.poetry.dependencies]
# requests = "^1.0.0"
requests-oauthlib = "^1.3.0"
requests = "^2.28.0"
"#,
        );

        let requests = deps
            .iter()
            .find(|d| d.name == "requests" && d.section.is_some())
            .unwrap();
        assert_eq!(requests.line_number, Some(8));

        let oauth = deps.iter().find(|d| d.name == "requests-oauthlib").unwrap();
        assert_eq!(oauth.line_number, Some(7));
    }

    /// Inline tables retain the actual declaration location.
    #[test]
    fn test_inline_table_declaration_has_a_location() {
        let deps = parse_str(
            r#"
[project]
dependencies = [ "requests>=2.28.0" ]
[tool.poetry]
dependencies = { numpy = "1.24.0" }
"#,
        );

        let numpy = deps.iter().find(|d| d.name == "numpy").unwrap();
        assert_eq!(numpy.line_number, Some(5));
        assert!(numpy.declaration_blocker().is_none());
        let requests = deps.iter().find(|d| d.name == "requests").unwrap();
        assert_eq!(requests.line_number, Some(3));
    }

    /// A spec the core model cannot represent must be reported as
    /// `Complex`, not vanish from the output.
    #[test]
    fn test_unmodelled_poetry_spec_survives_as_complex() {
        let deps = parse_str(
            r#"
[tool.poetry.dependencies]
weird = "===1.0+local"
"#,
        );

        let weird = deps.iter().find(|d| d.name == "weird").unwrap();
        assert!(matches!(weird.version_spec, VersionSpec::Complex(_)));
        assert!(!weird.version_spec.is_rewritable());
    }

    /// Git/path/multi-constraint Poetry entries have no PyPI version
    /// to check, and must not be reported with a fabricated one.
    #[test]
    fn test_poetry_direct_sources_are_reported_without_a_registry() {
        let deps = parse_str(
            r#"
[tool.poetry.dependencies]
fromgit = {git = "https://github.com/o/r.git", rev = "abc"}
frompath = {path = "../local"}
multi = [{version = "^1.0", python = "<3.9"}, {version = "^2.0", python = ">=3.9"}]
normal = "^3.0.0"
"#,
        );

        for name in ["fromgit", "frompath"] {
            assert_eq!(
                deps.iter().find(|dep| dep.name == name).unwrap().source,
                Source::Direct
            );
        }
        assert!(!deps.iter().any(|d| d.name == "multi"));
        assert!(deps.iter().any(|d| d.name == "normal"));
    }

    #[test]
    fn reports_malformed_requirements_and_poetry_constraint_lists() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = dir.path().join("pyproject.toml");
        fs::write(
            &path,
            r#"
[project]
dependencies = ["good>=1", "bad requirement", 7, "https://example.invalid/pkg.whl"]

[tool.poetry.dependencies]
multi = [{version = "^1"}, {version = "^2"}]
"#,
        )
        .unwrap();
        let (dependencies, unchecked) = PyProjectParser::new().parse_all(&path).unwrap();
        assert_eq!(dependencies.len(), 1);
        assert_eq!(unchecked.len(), 4);
        assert_eq!(unchecked[0].class, UncheckedClass::InvalidDeclaration);
        assert_eq!(unchecked[1].class, UncheckedClass::InvalidDeclaration);
        assert_eq!(unchecked[2].class, UncheckedClass::UnsupportedSource);
        assert_eq!(unchecked[3].key, "multi");
        assert_eq!(unchecked[3].class, UncheckedClass::AmbiguousRegistry);
    }

    #[test]
    fn test_direct_reference_is_not_a_package_name() {
        let deps = parse_str(
            r#"
[project]
dependencies = [
    "mypkg @ git+https://github.com/o/r.git",
    "requests>=2.28.0",
]
"#,
        );

        assert_eq!(deps.len(), 2);
        assert_eq!(deps[0].name, "mypkg");
        assert_eq!(deps[0].source, Source::Direct);
        assert_eq!(deps[1].name, "requests");
    }
}
