use super::{Dependency, DependencyParser};
use anyhow::{Context, Result};
use check_updates_core::VersionSpec;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use toml::Value;

/// Parser for Cargo.toml files
pub struct CargoTomlParser {
    /// Workspace dependency metadata resolved from root Cargo.toml [workspace.dependencies]
    workspace_deps: HashMap<String, WorkspaceDependency>,
    /// Path to the root Cargo.toml (for correct source_file attribution on workspace deps)
    workspace_root: Option<std::path::PathBuf>,
}

/// A declaration as the manifest wrote it, plus who consumes it.
///
/// `dep.source_file` is where the updater writes, which for a `.workspace =
/// true` dependency is the root manifest. The package that actually depends on
/// the crate is a different fact - the manifest that was parsed - and Cargo.lock
/// can only prove a version for that package's edges.
#[derive(Debug, Clone)]
pub struct Declaration {
    pub dep: Dependency,
    /// `[package].name` of the manifest that consumes the dependency. `None`
    /// for a `[workspace.dependencies]` entry, which declares a requirement
    /// but makes nothing depend on it.
    pub consumer: Option<String>,
    /// The Cargo requirement exactly as written.
    pub requirement: String,
    /// Which registry the dependency resolves from.
    pub source: DeclaredSource,
}

/// The registry a declaration names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeclaredSource {
    CratesIo,
    /// `registry = "name"`.
    Registry(String),
    /// A registry selection ccu cannot honor (`registry-index`, a
    /// non-string `registry`), with the reason.
    Unsupported(String),
}

impl DeclaredSource {
    fn of(value: &Value) -> Self {
        let Value::Table(table) = value else {
            return Self::CratesIo;
        };
        if table.contains_key("registry-index") {
            return Self::Unsupported(
                "registry-index is unstable and not supported by ccu".to_string(),
            );
        }
        match table.get("registry") {
            None => Self::CratesIo,
            Some(Value::String(name)) => Self::Registry(name.clone()),
            Some(_) => Self::Unsupported("the registry key is not a string".to_string()),
        }
    }

    /// The registry part of the dependency's identity.
    pub fn identity(&self) -> Option<String> {
        match self {
            Self::CratesIo => None,
            Self::Registry(name) => Some(name.clone()),
            Self::Unsupported(_) => Some("<unsupported registry>".to_string()),
        }
    }
}

#[derive(Debug, Clone)]
struct WorkspaceDependency {
    package_name: String,
    version: String,
    manifest_key: Option<String>,
    source: DeclaredSource,
}

impl CargoTomlParser {
    pub fn new() -> Self {
        Self {
            workspace_deps: HashMap::new(),
            workspace_root: None,
        }
    }

    /// Extract [workspace.dependencies] version map from a root Cargo.toml path.
    /// Call this before parsing member crates so `.workspace = true` deps can be resolved.
    pub fn load_workspace_deps(&mut self, root_cargo_toml: &Path) -> Result<()> {
        let content = fs::read_to_string(root_cargo_toml)
            .with_context(|| format!("Failed to read {}", root_cargo_toml.display()))?;

        let parsed: Value = toml::from_str(&content)
            .with_context(|| format!("Failed to parse TOML in {}", root_cargo_toml.display()))?;

        if let Some(workspace) = parsed.get("workspace").and_then(|v| v.as_table())
            && let Some(deps) = workspace.get("dependencies").and_then(|v| v.as_table())
        {
            for (key, value) in deps {
                if let Some(version) = self.extract_version(value) {
                    let package_name =
                        Self::extract_package_rename(value).unwrap_or_else(|| key.clone());
                    let manifest_key = if package_name == *key {
                        None
                    } else {
                        Some(key.clone())
                    };
                    self.workspace_deps.insert(
                        key.clone(),
                        WorkspaceDependency {
                            package_name,
                            version,
                            manifest_key,
                            source: DeclaredSource::of(value),
                        },
                    );
                }
            }
        }

        if !self.workspace_deps.is_empty() {
            self.workspace_root = Some(root_cargo_toml.to_path_buf());
        }

        Ok(())
    }

    /// Parse dependencies from a TOML table
    fn parse_deps_table(
        &self,
        table: &toml::map::Map<String, Value>,
        source_file: &Path,
        content: &str,
        section: &str,
        section_path: &[&str],
        consumer: Option<&str>,
    ) -> Vec<Declaration> {
        let mut deps = Vec::new();

        // The root manifest is where workspace-inherited deps are declared, so
        // their line numbers are looked up in its text. Read it once for the
        // whole table rather than once per inherited dependency.
        let root_content = self
            .workspace_root
            .as_deref()
            .filter(|root_path| *root_path != source_file)
            .and_then(|root_path| fs::read_to_string(root_path).ok());

        for (key, value) in table {
            let is_workspace_ref = Self::is_workspace_reference(value);
            // Resolve a `package = "..."` rename if present.
            // `name` is the upstream crate name we'll query on crates.io;
            // `key` stays as the local table key for the updater to find.
            let (name, manifest_key) =
                if is_workspace_ref && let Some(workspace_dep) = self.workspace_deps.get(key) {
                    (
                        workspace_dep.package_name.clone(),
                        workspace_dep.manifest_key.clone(),
                    )
                } else {
                    match Self::extract_package_rename(value) {
                        Some(upstream) => (upstream, Some(key.clone())),
                        None => (key.clone(), None),
                    }
                };

            if let Some(version_str) = self.extract_version_or_workspace(key, value) {
                // For workspace references resolved from root, point source_file
                // to the root Cargo.toml where the version is actually defined
                let effective_source = if is_workspace_ref {
                    self.workspace_root.as_deref().unwrap_or(source_file)
                } else {
                    source_file
                };

                // For workspace refs, find the line in the root content instead,
                // under [workspace.dependencies] where the version really lives.
                // When the root package itself inherits, `content` is the root:
                // the declaration is still its [workspace.dependencies] line, so
                // the root and every member share one write declaration.
                let (line_content, line_number) = match (is_workspace_ref, root_content.as_deref())
                {
                    (true, Some(root)) => (
                        root,
                        Self::find_line_number(root, &["workspace", "dependencies"], key),
                    ),
                    (true, None) => (
                        content,
                        Self::find_line_number(content, &["workspace", "dependencies"], key),
                    ),
                    _ => (content, Self::find_line_number(content, section_path, key)),
                };
                let original_line = line_number
                    .and_then(|n| line_content.lines().nth(n.saturating_sub(1)))
                    .unwrap_or("")
                    .to_string();

                // A requirement core cannot model is still a real declaration:
                // it is kept as an unmodellable spec (reported, never written)
                // and the lock lookup evaluates the raw requirement itself.
                let version_spec = Self::parse_cargo_version(&version_str)
                    .unwrap_or_else(|_| VersionSpec::Complex(version_str.clone()));
                // An inherited dependency resolves from the registry its
                // workspace declaration names.
                let declared_source = match self.workspace_deps.get(key) {
                    Some(workspace_dep) if is_workspace_ref => workspace_dep.source.clone(),
                    _ => DeclaredSource::of(value),
                };
                {
                    deps.push(Declaration {
                        dep: Dependency {
                            name,
                            version_spec,
                            source_file: effective_source.to_path_buf(),
                            line_number,
                            original_line,
                            manifest_key,
                            // `section` is where the updater writes. An
                            // inherited dependency is written at its
                            // [workspace.dependencies] line in the root, never
                            // in the consumer's table name applied to the root,
                            // which could hit the root's own unrelated entry.
                            section: Some(if is_workspace_ref {
                                "workspace.dependencies".to_string()
                            } else {
                                section.to_string()
                            }),
                            registry: declared_source.identity(),
                        },
                        consumer: consumer.map(str::to_string),
                        requirement: version_str,
                        source: declared_source,
                    });
                }
            }
        }

        deps
    }

    /// If this dependency uses `package = "..."` to rename the upstream crate
    /// (e.g. `tokio1_crate = { package = "tokio", version = "1" }`), return
    /// the upstream name.
    fn extract_package_rename(value: &Value) -> Option<String> {
        if let Value::Table(table) = value {
            table
                .get("package")
                .and_then(Value::as_str)
                .map(String::from)
        } else {
            None
        }
    }

    /// Check if a dependency value is a workspace reference (`.workspace = true`)
    fn is_workspace_reference(value: &Value) -> bool {
        if let Value::Table(table) = value {
            table.get("workspace").and_then(Value::as_bool) == Some(true)
        } else {
            false
        }
    }

    /// Parse a Cargo version spec (bare versions are caret in Cargo semantics)
    fn parse_cargo_version(s: &str) -> Result<VersionSpec> {
        let s = s.trim();

        // If it has an operator, use standard parsing
        if s.starts_with('^')
            || s.starts_with('~')
            || s.starts_with('>')
            || s.starts_with('<')
            || s.starts_with('=')
            || s.contains('*')
            || s.contains(',')
        {
            return VersionSpec::parse(s).map_err(|e| anyhow::anyhow!("{e}"));
        }

        // Bare version in Cargo means caret (^)
        // e.g., "1.0" means "^1.0" which allows 1.x but not 2.0
        VersionSpec::parse(&format!("^{s}")).map_err(|e| anyhow::anyhow!("{e}"))
    }

    /// Extract version string from a dependency value, resolving `.workspace = true`
    /// against the loaded workspace dependencies when needed.
    fn extract_version_or_workspace(&self, name: &str, value: &Value) -> Option<String> {
        // First try direct version extraction
        if let Some(version) = self.extract_version(value) {
            return Some(version);
        }

        // Check for .workspace = true (shows up as a table with workspace = true)
        if let Value::Table(table) = value
            && table.get("workspace").and_then(Value::as_bool) == Some(true)
        {
            // Skip path/git deps even if workspace = true
            if table.contains_key("git") || table.contains_key("path") {
                return None;
            }
            return self.workspace_deps.get(name).map(|dep| dep.version.clone());
        }

        None
    }

    /// Extract version string from a dependency value (without workspace resolution)
    fn extract_version(&self, value: &Value) -> Option<String> {
        match value {
            // Simple string version: serde = "1.0"
            Value::String(s) => Some(s.clone()),
            // Table with version: serde = { version = "1.0", features = [...] }
            Value::Table(table) => {
                // Skip dependencies with git or path (no version from crates.io)
                if table.contains_key("git") || table.contains_key("path") {
                    return None;
                }
                table
                    .get("version")
                    .and_then(|v| v.as_str())
                    .map(String::from)
            }
            _ => None,
        }
    }

    /// Find the line number a dependency is declared on.
    ///
    /// The lookup goes through `toml_edit`, which records a byte span for every
    /// key it parses, so the answer is the span of *this* key inside *this*
    /// section - not the first line of the file that happens to mention the
    /// name. A text scan cannot tell `tokio = []` under `[features]` apart from
    /// the real declaration; the span can.
    ///
    /// `None` when the section or key is not found, or when the document does
    /// not reparse. ccu's updater edits through `toml_edit`, not by line, so
    /// this is display and JSON data only - but it must still be honest: a
    /// wrong line is worse than no line.
    fn find_line_number(content: &str, section_path: &[&str], key: &str) -> Option<usize> {
        let doc = toml_edit::Document::parse(content).ok()?;

        let mut item = doc.as_item();
        for segment in section_path {
            item = item.as_table_like()?.get(segment)?;
        }

        let (found_key, value) = item.as_table_like()?.get_key_value(key)?;
        let span = found_key.span().or_else(|| value.span())?;
        let prefix = content.get(..span.start)?;
        Some(prefix.matches('\n').count() + 1)
    }
}

impl Default for CargoTomlParser {
    fn default() -> Self {
        Self::new()
    }
}

impl CargoTomlParser {
    /// Every declaration in `path`, with its consumer and raw requirement.
    pub fn parse_declarations(&self, path: &Path) -> Result<Vec<Declaration>> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read {}", path.display()))?;

        let parsed: Value = toml::from_str(&content)
            .with_context(|| format!("Failed to parse TOML in {}", path.display()))?;

        let consumer = parsed
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(Value::as_str);

        let mut all_deps = Vec::new();

        for kind in ["dependencies", "dev-dependencies", "build-dependencies"] {
            if let Some(deps) = parsed.get(kind).and_then(|v| v.as_table()) {
                all_deps.extend(self.parse_deps_table(deps, path, &content, kind, &[kind], consumer));
            }
        }

        // Parse [workspace.dependencies]. These declare requirements without
        // consuming anything, so they carry no consumer.
        if let Some(workspace) = parsed.get("workspace").and_then(|v| v.as_table())
            && let Some(deps) = workspace.get("dependencies").and_then(|v| v.as_table())
        {
            all_deps.extend(self.parse_deps_table(
                deps,
                path,
                &content,
                "workspace.dependencies",
                &["workspace", "dependencies"],
                None,
            ));
        }

        // Parse [target.'cfg(...)'.{dependencies,dev-dependencies,build-dependencies}].
        // All three are legal under a target and the updater resolves all three,
        // so reading only two would leave platform-specific build deps unchecked.
        if let Some(target) = parsed.get("target").and_then(|v| v.as_table()) {
            for (target_name, target_value) in target {
                if let Some(target_table) = target_value.as_table() {
                    for kind in ["dependencies", "dev-dependencies", "build-dependencies"] {
                        if let Some(deps) = target_table.get(kind).and_then(|v| v.as_table()) {
                            all_deps.extend(self.parse_deps_table(
                                deps,
                                path,
                                &content,
                                &format!("target.{target_name}.{kind}"),
                                &["target", target_name, kind],
                                consumer,
                            ));
                        }
                    }
                }
            }
        }

        Ok(all_deps)
    }
}

impl DependencyParser for CargoTomlParser {
    fn parse(&self, path: &Path) -> Result<Vec<Dependency>> {
        Ok(self
            .parse_declarations(path)?
            .into_iter()
            .map(|d| d.dep)
            .collect())
    }

    fn can_parse(&self, path: &Path) -> bool {
        path.file_name().map(|n| n == "Cargo.toml").unwrap_or(false)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use tempfile::{NamedTempFile, TempDir};

    // A root package that inherits its own [workspace.dependencies] entry shares
    // the write declaration (same file and line) with every inheriting member,
    // and is recorded as a consumer of it.
    #[test]
    fn a_root_package_inheriting_shares_the_workspace_declaration() -> Result<()> {
        let tmp = TempDir::new()?;
        let root = tmp.path().join("Cargo.toml");
        fs::write(
            &root,
            "[package]\nname = \"root\"\nversion = \"0.1.0\"\n\n[dependencies]\nserde.workspace = true\n\n[workspace]\nmembers = []\n\n[workspace.dependencies]\nserde = \"1\"\n",
        )?;

        let mut parser = CargoTomlParser::new();
        parser.load_workspace_deps(&root)?;
        let decls = parser.parse_declarations(&root)?;

        let inherited = decls
            .iter()
            .find(|d| d.consumer.is_some())
            .expect("inherited entry");
        let declared = decls
            .iter()
            .find(|d| d.consumer.is_none())
            .expect("workspace entry");
        assert_eq!(inherited.dep.line_number, declared.dep.line_number);
        // Written at the workspace declaration, not the root's [dependencies].
        assert_eq!(inherited.dep.section.as_deref(), Some("workspace.dependencies"));
        assert_eq!(inherited.consumer.as_deref(), Some("root"));
        assert_eq!(declared.consumer, None);
        assert_eq!(inherited.requirement, "1");
        Ok(())
    }

    // The registry a declaration names is part of its identity, survives
    // workspace inheritance, and an unsupported selection is never read as
    // "no registry".
    #[test]
    fn registry_selection_is_kept_through_inheritance() -> Result<()> {
        let tmp = TempDir::new()?;
        let root = tmp.path().join("Cargo.toml");
        fs::write(
            &root,
            "[workspace]\nmembers = [\"m\"]\n\n[workspace.dependencies]\nfoo = { version = \"1\", registry = \"priv\" }\n",
        )?;
        fs::create_dir_all(tmp.path().join("m"))?;
        let member = tmp.path().join("m/Cargo.toml");
        fs::write(
            &member,
            "[package]\nname = \"m\"\nversion = \"0.1.0\"\n\n[dependencies]\nfoo.workspace = true\nbar = \"2\"\nbaz = { version = \"1\", registry-index = \"sparse+https://x.test/\" }\nqux = { version = \"1\", registry = 7 }\n",
        )?;

        let mut parser = CargoTomlParser::new();
        parser.load_workspace_deps(&root)?;
        let decls = parser.parse_declarations(&member)?;
        let source = |name: &str| {
            decls
                .iter()
                .find(|d| d.dep.name == name)
                .map(|d| (d.source.clone(), d.dep.registry.clone()))
                .expect("declared")
        };
        assert_eq!(
            source("foo"),
            (DeclaredSource::Registry("priv".to_string()), Some("priv".to_string()))
        );
        assert_eq!(source("bar"), (DeclaredSource::CratesIo, None));
        assert!(matches!(source("baz").0, DeclaredSource::Unsupported(_)));
        assert!(matches!(source("qux").0, DeclaredSource::Unsupported(_)));
        Ok(())
    }

    // A requirement core cannot model is kept, not dropped.
    #[test]
    fn an_unmodellable_requirement_is_kept() -> Result<()> {
        let mut file = NamedTempFile::new()?;
        writeln!(
            file,
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nfoo = \"^1, <2\"\n"
        )?;
        let decls = CargoTomlParser::new().parse_declarations(file.path())?;
        assert_eq!(decls.len(), 1);
        assert_eq!(decls[0].requirement, "^1, <2");
        Ok(())
    }

    #[test]
    fn test_parse_simple_deps() -> Result<()> {
        let mut file = NamedTempFile::new()?;
        writeln!(
            file,
            r#"
[package]
name = "test"
version = "0.1.0"

[dependencies]
serde = "1.0"
tokio = {{ version = "1.0", features = ["full"] }}
"#
        )?;

        let parser = CargoTomlParser::new();
        let deps = parser.parse(file.path())?;

        assert_eq!(deps.len(), 2);

        let serde_dep = deps.iter().find(|d| d.name == "serde").unwrap();
        assert_eq!(serde_dep.version_spec.version_string().unwrap(), "1.0");

        let tokio_dep = deps.iter().find(|d| d.name == "tokio").unwrap();
        assert_eq!(tokio_dep.version_spec.version_string().unwrap(), "1.0");

        Ok(())
    }

    #[test]
    fn line_number_ignores_same_named_key_in_another_section() -> Result<()> {
        let mut file = NamedTempFile::new()?;
        writeln!(
            file,
            r#"
[package]
name = "test"
version = "0.1.0"

[features]
default = []
tokio = []

[dependencies]
tokio = {{ version = "1.0", features = ["full"] }}
"#
        )?;

        let parser = CargoTomlParser::new();
        let deps = parser.parse(file.path())?;

        let tokio_dep = deps.iter().find(|d| d.name == "tokio").unwrap();
        // The declaration is the [dependencies] entry, not `tokio = []`
        // under [features] eight lines earlier.
        assert_eq!(tokio_dep.line_number, Some(11));
        assert!(tokio_dep.original_line.contains("version"));

        Ok(())
    }

    #[test]
    fn test_skip_git_deps() -> Result<()> {
        let mut file = NamedTempFile::new()?;
        writeln!(
            file,
            r#"
[dependencies]
serde = "1.0"
my-crate = {{ git = "https://github.com/foo/bar" }}
local-crate = {{ path = "../local" }}
"#
        )?;

        let parser = CargoTomlParser::new();
        let deps = parser.parse(file.path())?;

        // Should only have serde, not git/path deps
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].name, "serde");

        Ok(())
    }

    #[test]
    fn test_parse_dev_and_build_deps() -> Result<()> {
        let mut file = NamedTempFile::new()?;
        writeln!(
            file,
            r#"
[dependencies]
serde = "1.0"

[dev-dependencies]
tempfile = "3.0"

[build-dependencies]
cc = "1.0"
"#
        )?;

        let parser = CargoTomlParser::new();
        let deps = parser.parse(file.path())?;

        assert_eq!(deps.len(), 3);
        assert!(deps.iter().any(|d| d.name == "serde"));
        assert!(deps.iter().any(|d| d.name == "tempfile"));
        assert!(deps.iter().any(|d| d.name == "cc"));

        Ok(())
    }

    /// All three dependency kinds under a `[target.'cfg(...)']` are read, and
    /// each records the fully qualified section the updater resolves against.
    #[test]
    fn test_parse_target_sections_including_build_dependencies() -> Result<()> {
        let mut file = NamedTempFile::new()?;
        writeln!(
            file,
            r#"
[target.'cfg(unix)'.dependencies]
libc = "0.2"

[target.'cfg(unix)'.dev-dependencies]
nix = "0.27"

[target.'cfg(windows)'.build-dependencies]
cc = "1.0"
"#
        )?;

        let parser = CargoTomlParser::new();
        let deps = parser.parse(file.path())?;

        assert_eq!(deps.len(), 3, "{deps:?}");

        let libc = deps.iter().find(|d| d.name == "libc").unwrap();
        assert_eq!(
            libc.section.as_deref(),
            Some("target.cfg(unix).dependencies")
        );

        let nix = deps.iter().find(|d| d.name == "nix").unwrap();
        assert_eq!(
            nix.section.as_deref(),
            Some("target.cfg(unix).dev-dependencies")
        );

        let cc = deps.iter().find(|d| d.name == "cc").unwrap();
        assert_eq!(
            cc.section.as_deref(),
            Some("target.cfg(windows).build-dependencies")
        );

        Ok(())
    }

    #[test]
    fn test_workspace_dep_resolution() -> Result<()> {
        let tmp = TempDir::new()?;

        // Create root Cargo.toml with [workspace.dependencies]
        let root_toml = tmp.path().join("Cargo.toml");
        fs::write(
            &root_toml,
            r#"
[workspace]
members = ["member"]

[workspace.dependencies]
serde = { version = "1.0.200", features = ["derive"] }
tokio = "1.38"
local-dep = { path = "../local" }
"#,
        )?;

        // Create member Cargo.toml with .workspace = true refs
        let member_dir = tmp.path().join("member");
        fs::create_dir(&member_dir)?;
        let member_toml = member_dir.join("Cargo.toml");
        fs::write(
            &member_toml,
            r#"
[package]
name = "member"
version = "0.1.0"

[dependencies]
serde.workspace = true
tokio.workspace = true
local-dep.workspace = true
direct-dep = "2.0"
"#,
        )?;

        let mut parser = CargoTomlParser::new();
        parser.load_workspace_deps(&root_toml)?;

        let deps = parser.parse(&member_toml)?;

        // serde and tokio resolved from workspace, direct-dep is direct,
        // local-dep is a path dep and should be skipped
        assert_eq!(
            deps.len(),
            3,
            "deps: {:?}",
            deps.iter().map(|d| &d.name).collect::<Vec<_>>()
        );

        let serde_dep = deps.iter().find(|d| d.name == "serde").expect("serde");
        assert_eq!(
            serde_dep.version_spec.version_string().expect("version"),
            "1.0.200"
        );
        // source_file should point to root Cargo.toml for workspace deps
        assert_eq!(serde_dep.source_file, root_toml);

        let tokio_dep = deps.iter().find(|d| d.name == "tokio").expect("tokio");
        assert_eq!(
            tokio_dep.version_spec.version_string().expect("version"),
            "1.38"
        );

        let direct = deps
            .iter()
            .find(|d| d.name == "direct-dep")
            .expect("direct-dep");
        assert_eq!(direct.source_file, member_toml);

        Ok(())
    }

    #[test]
    fn test_workspace_deps_without_load() -> Result<()> {
        // Without calling load_workspace_deps, .workspace = true deps should be silently skipped
        let mut file = NamedTempFile::new()?;
        writeln!(
            file,
            r#"
[dependencies]
serde.workspace = true
direct = "1.0"
"#
        )?;

        let parser = CargoTomlParser::new();
        let deps = parser.parse(file.path())?;

        // Only direct dep should be found
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].name, "direct");

        Ok(())
    }

    #[test]
    fn test_workspace_renamed_dep_resolution() -> Result<()> {
        let tmp = TempDir::new()?;

        let root_toml = tmp.path().join("Cargo.toml");
        fs::write(
            &root_toml,
            r#"
[workspace]
members = ["member"]

[workspace.dependencies]
tokio1_crate = { package = "tokio", version = "1.38" }
"#,
        )?;

        let member_dir = tmp.path().join("member");
        fs::create_dir(&member_dir)?;
        let member_toml = member_dir.join("Cargo.toml");
        fs::write(
            &member_toml,
            r#"
[package]
name = "member"
version = "0.1.0"

[dependencies]
tokio1_crate.workspace = true
"#,
        )?;

        let mut parser = CargoTomlParser::new();
        parser.load_workspace_deps(&root_toml)?;

        let deps = parser.parse(&member_toml)?;

        assert_eq!(deps.len(), 1);
        let dep = &deps[0];
        assert_eq!(dep.name, "tokio");
        assert_eq!(dep.manifest_key.as_deref(), Some("tokio1_crate"));
        assert_eq!(dep.source_file, root_toml);
        assert_eq!(dep.version_spec.version_string().expect("version"), "1.38");

        Ok(())
    }

    #[test]
    fn test_renamed_dep_with_package_key() -> Result<()> {
        let mut file = NamedTempFile::new()?;
        writeln!(
            file,
            r#"
[package]
name = "test"
version = "0.1.0"

[dependencies]
serde = "1.0"
tokio1_crate = {{ package = "tokio", version = "1.0" }}
"#
        )?;

        let parser = CargoTomlParser::new();
        let deps = parser.parse(file.path())?;

        assert_eq!(deps.len(), 2);

        let serde_dep = deps.iter().find(|d| d.name == "serde").unwrap();
        assert_eq!(serde_dep.name, "serde");
        assert_eq!(serde_dep.manifest_key, None);

        // Renamed: name is the upstream "tokio", manifest_key preserves the
        // local "tokio1_crate" so the updater can find the table entry.
        let tokio_dep = deps.iter().find(|d| d.name == "tokio").unwrap();
        assert_eq!(tokio_dep.name, "tokio");
        assert_eq!(tokio_dep.manifest_key.as_deref(), Some("tokio1_crate"));

        Ok(())
    }
}
