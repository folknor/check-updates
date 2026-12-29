use super::pep508;
use super::{Dependency, DependencyParser, ManifestFile};
use crate::detector::uv_workspace;
use anyhow::{Context, Result};
use check_updates_core::VersionSpec;
use check_updates_core::manifest::toml_string_span;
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
    source: ManifestFile,
    dependencies: Vec<Dependency>,
    unchecked: Vec<Unchecked>,
    uv: UvContext,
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
            if package_source == Source::PyPi
                && let Some(reason) = &self.uv.indeterminate
            {
                let mut entry = Unchecked::new(
                    self.path,
                    section,
                    &format!("{section}[{index}]"),
                    requirement.unwrap_or_default(),
                    UncheckedClass::AmbiguousRegistry,
                    reason,
                );
                entry.package = Some(name);
                self.unchecked.push(entry);
                continue;
            }

            let literal = value
                .span()
                .and_then(|span| toml_string_span(self.text, span));
            let location = literal
                .and_then(|literal| {
                    let span = req.specifier_span.clone()?;
                    // PEP 508 offsets refer to decoded text. An escape
                    // before or inside the specifier can move either end.
                    // Keep the declaration identity until both raw offsets
                    // are proven. Escapes after the specifier are harmless.
                    if !self.text[literal.clone()].starts_with(requirement?.get(..span.end)?) {
                        return None;
                    }
                    self.source.locate(
                        literal.start + span.start..literal.start + span.end,
                        RequirementSyntax::Python,
                    )
                })
                .or_else(|| self.source.identify(value.span()?));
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

    /// The evidence is this file and the project-local uv settings that govern
    /// it (see `UvContext`). User or system `uv.toml` and `UV_*` variables in
    /// pcu's own environment are deliberately not read: they do not say which
    /// configuration resolved the project, and seeding the source from them
    /// would also skip a lock that records the registry each pin came from.
    /// Without a lock we still report against the project's settings.
    /// Predicting a future install would require an explicit installer
    /// and the configuration effective for that invocation.
    fn index_source(&self, name: &str, section: &str) -> Source {
        // A member's entry shadows the workspace root's whole entry.
        let entry = [&self.uv.member_sources, &self.uv.root_sources]
            .into_iter()
            .flatten()
            .find_map(|sources| {
                sources
                    .iter()
                    .find(|(key, _)| pep508::normalize_name(key) == name)
                    .map(|(_, value)| value)
            });
        if let Some(value) = entry {
            if let Some(table) = value.as_table()
                && !["marker", "extra", "group"]
                    .into_iter()
                    .any(|key| table.contains_key(key))
            {
                return if table.contains_key("index") {
                    Source::AlternateRegistry
                } else {
                    Source::Direct
                };
            }
            // A source list, a marker, or an extra or group selector can
            // route this requirement differently across environments and
            // installs. A public query would be speculative.
            return Source::AmbiguousRegistry;
        }

        if self.uv.off_pypi {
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
                .and_then(|span| self.source.locate(span, RequirementSyntax::Python))
                .map(|location| {
                    if requirement.trim_start().starts_with("==") {
                        location
                    } else {
                        location.with_poetry_spelling()
                    }
                })
                .or_else(|| self.source.identify(value.span()?));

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

/// The project-local uv configuration that decides where a plain requirement
/// in this manifest resolves from.
///
/// uv reads `tool.uv.sources` from the declaring project and, for a workspace
/// member, falls back to the root's entry for the same name. Index settings
/// come from the project whose settings govern resolution: the workspace root
/// for a member, the manifest itself otherwise. A `uv.toml` beside that
/// project's `pyproject.toml` replaces its `tool.uv` settings. A member's own
/// `[[tool.uv.index]]` matters only for its named `index` sources, which are
/// already alternate registries. A manifest with a Poetry or PDM table keeps
/// its own file's settings and joins no uv workspace.
///
/// The rules are conservative: a setting that might route off PyPI makes the
/// requirement ambiguous. `no-sources` and the PyPI identity of a named index
/// are not modelled, so those declarations stay unchecked rather than
/// compared.
#[derive(Default)]
struct UvContext {
    member_sources: Option<toml::Table>,
    root_sources: Option<toml::Table>,
    off_pypi: bool,
    /// Why the governing configuration could not be read. Declarations whose
    /// source depends on it are reported unchecked with this reason.
    indeterminate: Option<String>,
}

impl UvContext {
    fn new(path: &Path, text: &str) -> Self {
        let mut context = Self::default();
        if let Err(reason) = context.read(path, text) {
            context.indeterminate = Some(reason);
        }
        context
    }

    /// A syntax error in the manifest itself is left to the document parse,
    /// which fails the whole file with better context.
    fn read(&mut self, path: &Path, text: &str) -> Result<(), String> {
        let Ok(document) = toml::from_str::<toml::Table>(text) else {
            return Ok(());
        };
        let (tool, own) = tool_uv(path, &document)?;
        self.member_sources = sources_of(path, own)?;
        if tool.is_some_and(|tool| tool.contains_key("poetry") || tool.contains_key("pdm")) {
            self.off_pypi = own
                .map(|uv| routes_off_pypi(path, uv))
                .transpose()?
                .unwrap_or(false);
            return Ok(());
        }
        let dir = super::parent_dir(path);
        self.off_pypi =
            match uv_workspace(dir, tool).map_err(|reason| reason.message().to_string())? {
                Some((root, document)) => {
                    let manifest = root.join("pyproject.toml");
                    let (_, uv) = tool_uv(&manifest, &document)?;
                    self.root_sources = sources_of(&manifest, uv)?;
                    governing_settings(&root, uv)?
                }
                None => governing_settings(dir, own)?,
            };
        Ok(())
    }
}

/// The `tool` and `tool.uv` tables of a pyproject document.
fn tool_uv<'a>(
    path: &Path,
    document: &'a toml::Table,
) -> Result<(Option<&'a toml::Table>, Option<&'a toml::Table>), String> {
    let table = |value: Option<&'a toml::Value>, key: &str| match value {
        None => Ok(None),
        Some(toml::Value::Table(table)) => Ok(Some(table)),
        Some(_) => Err(malformed(path, key, "a table")),
    };
    let tool = table(document.get("tool"), "tool")?;
    let uv = table(tool.and_then(|tool| tool.get("uv")), "tool.uv")?;
    Ok((tool, uv))
}

fn malformed(path: &Path, key: &str, expected: &str) -> String {
    format!(
        "{} sets {key} to something other than {expected}",
        path.display()
    )
}

/// The `sources` table of a `tool.uv` table. A value of another type leaves
/// the sources unknown, which is not the same as having none.
fn sources_of(path: &Path, uv: Option<&toml::Table>) -> Result<Option<toml::Table>, String> {
    match uv.and_then(|uv| uv.get("sources")) {
        None => Ok(None),
        Some(toml::Value::Table(sources)) => Ok(Some(sources.clone())),
        Some(_) => Err(malformed(path, "tool.uv.sources", "a table")),
    }
}

/// Whether the uv settings of the project in `dir` may route a plain
/// requirement off PyPI. `pyproject_uv` is that project's `tool.uv` table.
fn governing_settings(dir: &Path, pyproject_uv: Option<&toml::Table>) -> Result<bool, String> {
    let path = dir.join("uv.toml");
    match fs::read_to_string(&path) {
        Ok(text) => {
            let settings = toml::from_str::<toml::Table>(&text)
                .map_err(|error| format!("could not parse {}: {error}", path.display()))?;
            routes_off_pypi(&path, &settings)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => pyproject_uv
            .map(|uv| routes_off_pypi(&dir.join("pyproject.toml"), uv))
            .transpose()
            .map(|routes| routes.unwrap_or(false)),
        Err(error) => Err(format!("could not read {}: {error}", path.display())),
    }
}

/// Whether valid uv settings may resolve a requirement without a pinned
/// source somewhere other than PyPI. A setting of the wrong shape is an
/// error naming it, so the affected rows say what could not be read.
fn routes_off_pypi(path: &Path, uv: &toml::Table) -> Result<bool, String> {
    let url = |value: &toml::Value, key: &str| {
        value
            .as_str()
            .map(|url| !super::is_pypi_index(url))
            .ok_or_else(|| malformed(path, key, "a URL string"))
    };
    let flag = |index: &toml::Table, key: &str| match index.get(key) {
        None => Ok(false),
        Some(value) => value
            .as_bool()
            .ok_or_else(|| malformed(path, &format!("index.{key}"), "a boolean")),
    };
    let list = |key: &str| match uv.get(key) {
        None => Ok(&[][..]),
        Some(value) => value
            .as_array()
            .map(Vec::as_slice)
            .ok_or_else(|| malformed(path, key, "an array")),
    };

    let mut routes = false;
    for index in list("index")? {
        let index = index
            .as_table()
            .ok_or_else(|| malformed(path, "index", "an array of tables"))?;
        // uv requires a URL on every index.
        let off = url(
            index
                .get("url")
                .ok_or_else(|| malformed(path, "index.url", "a URL string"))?,
            "index.url",
        )?;
        let (explicit, default) = (flag(index, "explicit")?, flag(index, "default")?);
        // An explicit index serves only pinned packages, but an explicit
        // default still removes PyPI for the rest.
        routes |= if explicit { default } else { off };
    }
    for key in ["index-url", "default-index"] {
        if let Some(value) = uv.get(key) {
            routes |= url(value, key)?;
        }
    }
    for value in list("extra-index-url")? {
        routes |= url(value, "extra-index-url")?;
    }
    routes |= !list("find-links")?.is_empty();
    if let Some(value) = uv.get("no-index") {
        routes |= value
            .as_bool()
            .ok_or_else(|| malformed(path, "no-index", "a boolean"))?;
    }
    Ok(routes)
}

impl PyProjectParser {
    pub fn parse_all(&self, path: &Path) -> Result<ParsedDeclarations<Dependency>> {
        let source = ManifestFile::read(path)?;
        let document = Document::parse(source.text.clone())
            .with_context(|| format!("Failed to parse TOML: {}", path.display()))?;
        let root = document.as_item();
        let uv = UvContext::new(path, document.raw());
        let mut manifest = Manifest {
            path,
            text: document.raw(),
            source,
            dependencies: Vec::new(),
            unchecked: Vec::new(),
            uv,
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

    #[cfg(unix)]
    #[test]
    fn a_symlink_outside_the_project_is_checked_but_not_writable() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let project = dir.path().join("project");
        fs::create_dir(&project).unwrap();
        fs::write(
            dir.path().join("shared.toml"),
            "[project]\ndependencies = [\"requests>=2\"]\n",
        )
        .unwrap();
        let link = project.join("pyproject.toml");
        std::os::unix::fs::symlink("../shared.toml", &link).unwrap();

        let (deps, unchecked) = PyProjectParser::new().parse_all(&link).unwrap();
        assert!(unchecked.is_empty());
        assert_eq!(deps.len(), 1);
        let location = deps[0].location.as_ref().unwrap();
        assert!(!location.is_writable());

        // A link to a file inside the same directory stays writable.
        fs::rename(dir.path().join("shared.toml"), project.join("real.toml")).unwrap();
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("real.toml", &link).unwrap();
        let (deps, _) = PyProjectParser::new().parse_all(&link).unwrap();
        assert!(deps[0].location.as_ref().unwrap().is_writable());
    }

    /// A workspace at `dir` with one member at `packages/a`.
    fn workspace(dir: &Path, root_uv: &str, member: &str) -> PathBuf {
        fs::write(
            dir.join("pyproject.toml"),
            format!("[project]\nname = \"root\"\n\n[tool.uv.workspace]\nmembers = [\"packages/*\"]\n{root_uv}"),
        )
        .unwrap();
        let member_dir = dir.join("packages/a");
        fs::create_dir_all(&member_dir).unwrap();
        let path = member_dir.join("pyproject.toml");
        fs::write(&path, member).unwrap();
        path
    }

    fn sources(path: &Path) -> Vec<(String, Source)> {
        let (deps, _) = PyProjectParser::new().parse_all(path).unwrap();
        deps.into_iter().map(|dep| (dep.name, dep.source)).collect()
    }

    #[test]
    fn a_workspace_member_inherits_the_roots_sources_unless_it_shadows_them() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let member = workspace(
            dir.path(),
            "[tool.uv.sources]\nfoo = { git = \"https://example.com/foo\" }\nbar = { index = \"private\" }\n",
            "[project]\nname = \"a\"\ndependencies = [\"foo>=1\", \"bar>=1\", \"baz>=1\"]\n\n\
             [tool.uv.sources]\nbar = { path = \"../bar\" }\n",
        );
        assert_eq!(
            sources(&member),
            [
                ("foo".to_string(), Source::Direct),
                ("bar".to_string(), Source::Direct),
                ("baz".to_string(), Source::PyPi),
            ]
        );
    }

    #[test]
    fn the_workspace_roots_indexes_govern_a_members_plain_requirements() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let plain = "[project]\nname = \"a\"\ndependencies = [\"foo>=1\"]\n";
        let private =
            "[[tool.uv.index]]\nname = \"private\"\nurl = \"https://example.com/simple\"\n";

        let member = workspace(dir.path(), private, plain);
        assert_eq!(sources(&member)[0].1, Source::AmbiguousRegistry);

        // A uv.toml beside the root replaces the root's tool.uv settings.
        fs::write(
            dir.path().join("uv.toml"),
            "index-url = \"https://pypi.org/simple\"\n",
        )
        .unwrap();
        assert_eq!(sources(&member)[0].1, Source::PyPi);
        fs::remove_file(dir.path().join("uv.toml")).unwrap();

        // A member's own index serves only its named sources.
        let member = workspace(dir.path(), "", &format!("{plain}\n{private}"));
        assert_eq!(sources(&member)[0].1, Source::PyPi);

        // With a public root manifest, a private default index in uv.toml is
        // the only evidence.
        fs::write(
            dir.path().join("uv.toml"),
            "default-index = \"https://example.com/simple\"\n",
        )
        .unwrap();
        assert_eq!(sources(&member)[0].1, Source::AmbiguousRegistry);
    }

    #[test]
    fn an_unreadable_workspace_root_leaves_plain_requirements_unchecked() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let member = workspace(
            dir.path(),
            "",
            "[project]\nname = \"a\"\ndependencies = [\"foo>=1\", \"bar @ https://example.com/bar.whl\"]\n",
        );
        fs::write(dir.path().join("pyproject.toml"), "[tool.uv.workspace\n").unwrap();
        let (deps, unchecked) = PyProjectParser::new().parse_all(&member).unwrap();
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].source, Source::Direct);
        assert_eq!(unchecked.len(), 1);
        assert_eq!(unchecked[0].class, UncheckedClass::AmbiguousRegistry);
        assert_eq!(unchecked[0].package.as_deref(), Some("foo"));
        assert!(
            unchecked[0].reason.contains("enclosing uv workspace"),
            "{}",
            unchecked[0].reason
        );

        // Sources of the wrong type are unknown, not absent.
        workspace(dir.path(), "[tool.uv]\nsources = []\n", "");
        fs::write(
            &member,
            "[project]\nname = \"a\"\ndependencies = [\"foo>=1\"]\n",
        )
        .unwrap();
        let (deps, unchecked) = PyProjectParser::new().parse_all(&member).unwrap();
        assert!(deps.is_empty());
        assert!(
            unchecked[0].reason.contains("tool.uv.sources"),
            "{}",
            unchecked[0].reason
        );
    }

    #[test]
    fn index_settings_count_by_their_effect() {
        let check =
            |text: &str| routes_off_pypi(Path::new("uv.toml"), &toml::from_str(text).unwrap());
        let routes = |text: &str| check(text).unwrap();
        assert!(!routes(
            "no-index = false\nextra-index-url = []\nfind-links = []\n"
        ));
        assert!(!routes("index-url = \"https://pypi.org/simple\"\n"));
        assert!(!routes(
            "[[index]]\nname = \"p\"\nurl = \"https://example.com/simple\"\nexplicit = true\n"
        ));
        assert!(routes(
            "[[index]]\nname = \"p\"\nurl = \"https://example.com/simple\"\nexplicit = true\ndefault = true\n"
        ));
        assert!(routes("no-index = true\n"));
        assert!(routes("find-links = [\"./wheels\"]\n"));

        // Malformed settings are errors that name the setting.
        for (text, key) in [
            (
                "[[index]]\nname = \"p\"\nurl = \"https://example.com/simple\"\nexplicit = true\ndefault = \"true\"\n",
                "index.default",
            ),
            (
                "[[index]]\nname = \"p\"\nurl = 42\nexplicit = true\n",
                "index.url",
            ),
            ("[[index]]\nname = \"p\"\nexplicit = true\n", "index.url"),
            ("no-index = \"yes\"\n", "no-index"),
            (
                "extra-index-url = \"https://example.com\"\n",
                "extra-index-url",
            ),
        ] {
            let error = check(text).unwrap_err();
            assert!(error.contains(key), "{error}");
        }
    }
}
