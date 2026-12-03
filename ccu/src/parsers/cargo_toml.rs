use super::{Dependency, DependencyParser};
use crate::detector::ManifestSnapshot;
use anyhow::Result;
use check_updates_core::VersionSpec;
use check_updates_core::manifest::{ManifestSource, toml_string_span};
use check_updates_core::types::Source;
use check_updates_core::unchecked::{ParsedDeclarations, Unchecked, UncheckedClass};
use check_updates_core::version::RequirementSyntax;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use toml::Value;

/// Parser for Cargo.toml files
pub struct CargoTomlParser {
    workspace: Option<WorkspaceManifest>,
}

type ParsedDeclaration = Result<Declaration, Box<Unchecked>>;

struct WorkspaceManifest {
    manifest: Manifest,
    dependencies: BTreeMap<String, ParsedDeclaration>,
}

struct Manifest {
    snapshot: ManifestSnapshot,
    document: Option<toml_edit::Document<Arc<str>>>,
    source: Option<ManifestSource>,
}

impl Manifest {
    fn from_snapshot(snapshot: ManifestSnapshot) -> Self {
        // The semantic values are shared with discovery. The editing document
        // supplies spans into the original text for precise write-back.
        let source = ManifestSource::new(&snapshot.path, &snapshot.content);
        let document = toml_edit::Document::parse(Arc::clone(&snapshot.content)).ok();
        Self {
            snapshot,
            document,
            source,
        }
    }
}

#[derive(Clone, Copy)]
pub enum ManifestRedirection {
    None,
    Patch,
    Replace,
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
}

fn manifest_source(value: &Value) -> Source {
    let Value::Table(table) = value else {
        return Source::CratesIo;
    };
    if table.contains_key("git") || table.contains_key("path") {
        return Source::Direct;
    }
    if table.contains_key("registry-index") {
        return Source::CargoRegistryIndex;
    }
    match table.get("registry") {
        None => Source::CratesIo,
        Some(Value::String(name)) if name == "crates-io" => Source::CratesIo,
        Some(Value::String(name)) => Source::CargoRegistry(name.clone()),
        Some(_) => Source::InvalidCargoRegistry,
    }
}

impl CargoTomlParser {
    pub fn new() -> Self {
        Self { workspace: None }
    }

    /// Load the root manifest before parsing packages that inherit from it.
    pub fn load_workspace_deps(&mut self, root_cargo_toml: &Path) -> Result<()> {
        self.load_workspace_snapshot(ManifestSnapshot::load(root_cargo_toml)?);
        Ok(())
    }

    /// Load workspace dependencies from the snapshot selected by discovery.
    pub fn load_workspace_snapshot(&mut self, snapshot: ManifestSnapshot) {
        let manifest = Manifest::from_snapshot(snapshot);
        let dependencies = Self::workspace_declarations(&manifest);
        self.workspace = Some(WorkspaceManifest {
            manifest,
            dependencies,
        });
    }

    pub fn workspace_redirection(&self) -> ManifestRedirection {
        match self
            .workspace
            .as_ref()
            .map(|root| &root.manifest.snapshot.parsed)
        {
            Some(root) if root.get("patch").is_some() => ManifestRedirection::Patch,
            Some(root) if root.get("replace").is_some() => ManifestRedirection::Replace,
            _ => ManifestRedirection::None,
        }
    }

    fn workspace_declarations(manifest: &Manifest) -> BTreeMap<String, ParsedDeclaration> {
        let section = ["workspace", "dependencies"];
        let Some(deps) = manifest
            .snapshot
            .parsed
            .get("workspace")
            .and_then(|workspace| workspace.get("dependencies"))
            .and_then(Value::as_table)
        else {
            return BTreeMap::new();
        };
        deps.iter()
            .map(|(key, value)| {
                (
                    key.clone(),
                    Self::parse_declaration(manifest, &section, key, value, None),
                )
            })
            .collect()
    }

    fn parse_deps_table(
        &self,
        table: &toml::Table,
        manifest: &Manifest,
        section: &[&str],
        consumer: Option<&str>,
    ) -> impl Iterator<Item = ParsedDeclaration> {
        table.iter().map(move |(key, value)| {
            if let Value::Table(table) = value
                && table.get("workspace").and_then(Value::as_bool) == Some(true)
            {
                let inherited = self
                    .workspace
                    .as_ref()
                    .and_then(|root| root.dependencies.get(key));
                let (class, reason) = match inherited {
                    _ if manifest_source(value) == Source::Direct => (
                        UncheckedClass::InvalidDeclaration,
                        "workspace inheritance cannot be combined with git or path",
                    ),
                    Some(Ok(declaration)) => {
                        let mut declaration = declaration.clone();
                        declaration.consumer = consumer.map(str::to_string);
                        return Ok(declaration);
                    }
                    Some(Err(_)) => (
                        UncheckedClass::UnresolvedWorkspace,
                        "the inherited workspace dependency has an invalid declaration",
                    ),
                    None => (
                        UncheckedClass::UnresolvedWorkspace,
                        "no matching workspace dependency was found",
                    ),
                };
                Err(Box::new(Unchecked::new(
                    &manifest.snapshot.path,
                    &section.join("."),
                    key,
                    value.to_string(),
                    class,
                    reason,
                )))
            } else {
                Self::parse_declaration(manifest, section, key, value, consumer)
            }
        })
    }

    fn parse_declaration(
        manifest: &Manifest,
        section: &[&str],
        key: &str,
        value: &Value,
        consumer: Option<&str>,
    ) -> ParsedDeclaration {
        let source = manifest_source(value);
        let requirement = match Self::extract_version(value) {
            Some(version) => version,
            None if source == Source::Direct => String::new(),
            None => {
                let reason = match value {
                    Value::Table(table) if table.contains_key("version") => {
                        "version is not a string"
                    }
                    Value::Table(_) => "no version was declared",
                    _ => "expected a version string or a dependency table",
                };
                return Err(Box::new(Unchecked::new(
                    &manifest.snapshot.path,
                    &section.join("."),
                    key,
                    value.to_string(),
                    UncheckedClass::InvalidDeclaration,
                    reason,
                )));
            }
        };
        let (name, manifest_key) = match Self::extract_package_rename(value) {
            Some(upstream) => (upstream, Some(key.to_string())),
            None => (key.to_string(), None),
        };
        let (line_number, location) = manifest.document.as_ref().map_or((None, None), |document| {
            let Some((declared_key, item)) = Self::declaration_item(document, section, key) else {
                return (None, None);
            };
            let raw = document.raw();
            let declaration_span = declared_key.span().or_else(|| item.span());
            let line = declaration_span
                .clone()
                .map(|span| raw[..span.start].matches('\n').count() + 1);
            let version = match item.as_table_like() {
                Some(table) => table.get("version"),
                None => Some(item),
            };
            let location = version
                .and_then(toml_edit::Item::span)
                .and_then(|span| toml_string_span(raw, span))
                .and_then(|span| {
                    manifest
                        .source
                        .as_ref()?
                        .locate(span, RequirementSyntax::Cargo)
                })
                .or_else(|| manifest.source.as_ref()?.identify(declaration_span?));
            (line, location)
        });

        // Keep the raw requirement for lock lookup even if core cannot model it.
        let original_line = if source == Source::Direct {
            value.to_string()
        } else {
            String::new()
        };
        let version_spec = Self::parse_cargo_version(&requirement)
            .unwrap_or_else(|_| VersionSpec::Complex(requirement.clone()));
        Ok(Declaration {
            dep: Dependency {
                name,
                version_spec,
                source_file: manifest.snapshot.path.clone(),
                line_number,
                original_line,
                location,
                manifest_key,
                section: Some(section.join(".")),
                source,
            },
            consumer: consumer.map(str::to_string),
            requirement,
        })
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

    /// Extract version string from a dependency value (without workspace resolution)
    fn extract_version(value: &Value) -> Option<String> {
        match value {
            // Simple string version: serde = "1.0"
            Value::String(s) => Some(s.clone()),
            // Table with version: serde = { version = "1.0", features = [...] }
            Value::Table(table) => table
                .get("version")
                .and_then(|v| v.as_str())
                .map(String::from),
            _ => None,
        }
    }

    fn declaration_item<'a>(
        doc: &'a toml_edit::Document<Arc<str>>,
        section_path: &[&str],
        key: &str,
    ) -> Option<(&'a toml_edit::Key, &'a toml_edit::Item)> {
        let mut item = doc.as_item();
        for segment in section_path {
            item = item.as_table_like()?.get(segment)?;
        }
        item.as_table_like()?.get_key_value(key)
    }
}

impl Default for CargoTomlParser {
    fn default() -> Self {
        Self::new()
    }
}

impl CargoTomlParser {
    /// Declarations available for lock lookup and update consumers.
    pub fn parse_declarations(&self, path: &Path) -> Result<Vec<Declaration>> {
        Ok(self.parse_all(path)?.0)
    }

    /// Every declaration in `path`, including entries that could not be read.
    pub fn parse_all(&self, path: &Path) -> Result<ParsedDeclarations<Declaration>> {
        if let Some(root) = self
            .workspace
            .as_ref()
            .filter(|root| root.manifest.snapshot.path == path)
        {
            return Ok(self.parse_manifest(&root.manifest, Some(root)));
        }
        Ok(self.parse_snapshot(&ManifestSnapshot::load(path)?))
    }

    /// Parse declarations and write locations from the manifest discovered on disk.
    pub fn parse_snapshot(&self, snapshot: &ManifestSnapshot) -> ParsedDeclarations<Declaration> {
        if let Some(root) = self.workspace.as_ref().filter(|root| {
            let loaded = &root.manifest.snapshot;
            loaded.path == snapshot.path && Arc::ptr_eq(&loaded.parsed, &snapshot.parsed)
        }) {
            return self.parse_manifest(&root.manifest, Some(root));
        }
        self.parse_manifest(&Manifest::from_snapshot(snapshot.clone()), None)
    }

    fn parse_manifest(
        &self,
        manifest: &Manifest,
        workspace: Option<&WorkspaceManifest>,
    ) -> ParsedDeclarations<Declaration> {
        let parsed = &manifest.snapshot.parsed;
        let consumer = parsed
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(Value::as_str);

        let mut all_deps = Vec::new();

        for kind in ["dependencies", "dev-dependencies", "build-dependencies"] {
            if let Some(deps) = parsed.get(kind).and_then(Value::as_table) {
                all_deps.extend(self.parse_deps_table(deps, manifest, &[kind], consumer));
            }
        }

        // Workspace declarations carry no consumer until a package inherits them.
        if let Some(root) = workspace {
            all_deps.extend(root.dependencies.values().cloned());
        } else {
            all_deps.extend(Self::workspace_declarations(manifest).into_values());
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
                                manifest,
                                &["target", target_name, kind],
                                consumer,
                            ));
                        }
                    }
                }
            }
        }

        let mut parsed = (Vec::new(), Vec::new());
        for declaration in all_deps {
            match declaration {
                Ok(declaration) => parsed.0.push(declaration),
                Err(unchecked) => parsed.1.push(*unchecked),
            }
        }
        parsed
    }
}

impl DependencyParser for CargoTomlParser {
    fn parse(&self, path: &Path) -> Result<Vec<Dependency>> {
        // The registry-only parser API is also used by consumers that expect
        // a version requirement. Project reports use parse_all.
        Ok(self
            .parse_declarations(path)?
            .into_iter()
            .map(|d| d.dep)
            .filter(|dep| dep.source != Source::Direct)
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

    #[test]
    fn discovery_snapshots_supply_member_and_workspace_declarations() -> Result<()> {
        let tmp = TempDir::new()?;
        let root = fs::canonicalize(tmp.path())?;
        let root_manifest = root.join("Cargo.toml");
        let member = root.join("member");
        let member_manifest = member.join("Cargo.toml");
        fs::create_dir(&member)?;
        fs::write(
            &root_manifest,
            "[workspace]\nmembers = [\"member\"]\n[workspace.dependencies]\nserde = \"1\"\n",
        )?;
        fs::write(
            &member_manifest,
            "[package]\nname = \"member\"\n[dependencies]\nserde.workspace = true\n",
        )?;

        let detector = crate::detector::ProjectDetector::new(member);
        let (manifests, workspace, workspace_manifest) = detector.detect_with_manifests()?;
        assert_eq!(workspace.root, root);
        assert_eq!(manifests.len(), 1);
        assert_eq!(manifests[0].path(), member_manifest);

        fs::write(&root_manifest, "[invalid")?;
        fs::write(&member_manifest, "[invalid")?;
        let mut parser = CargoTomlParser::new();
        parser.load_workspace_snapshot(workspace_manifest.expect("workspace snapshot"));
        let (declarations, unchecked) = parser.parse_snapshot(&manifests[0]);
        assert!(unchecked.is_empty());
        assert_eq!(declarations.len(), 1);
        let inherited = &declarations[0];
        assert_eq!(inherited.consumer.as_deref(), Some("member"));
        assert_eq!(inherited.requirement, "1");
        assert_eq!(inherited.dep.source_file, root_manifest);
        assert_eq!(inherited.dep.line_number, Some(4));
        assert!(inherited.dep.declaration_id().is_some());
        Ok(())
    }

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
        assert_eq!(inherited.dep.line_number, Some(12));
        assert_eq!(inherited.dep.line_number, declared.dep.line_number);
        assert_eq!(
            inherited.dep.declaration_id(),
            declared.dep.declaration_id()
        );
        assert_eq!(inherited.dep.source_file, declared.dep.source_file);
        // Written at the workspace declaration, not the root's [dependencies].
        assert_eq!(
            inherited.dep.section.as_deref(),
            Some("workspace.dependencies")
        );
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
                .map(|d| d.dep.source.clone())
                .expect("declared")
        };
        assert_eq!(source("foo"), Source::CargoRegistry("priv".to_string()));
        assert_eq!(source("bar"), Source::CratesIo);
        assert_eq!(source("baz"), Source::CargoRegistryIndex);
        assert_eq!(source("qux"), Source::InvalidCargoRegistry);
        Ok(())
    }

    // A requirement core cannot model is kept, not dropped.
    #[test]
    fn reports_invalid_and_unresolved_declarations() -> Result<()> {
        let dir = tempfile::tempdir_in(".")?;
        let path = dir.path().join("Cargo.toml");
        fs::write(
            &path,
            r#"
[dependencies]
valid = "1"
missing = { features = ["std"] }
wrong = { version = 3 }
inherited = { workspace = true }
contradictory = { workspace = true, path = "../local" }
local = { path = "../local" }
"#,
        )?;

        let (declarations, unchecked) = CargoTomlParser::new().parse_all(&path)?;
        assert_eq!(declarations.len(), 2);
        assert_eq!(unchecked.len(), 4);
        for (key, class) in [
            ("missing", UncheckedClass::InvalidDeclaration),
            ("wrong", UncheckedClass::InvalidDeclaration),
            ("inherited", UncheckedClass::UnresolvedWorkspace),
            ("contradictory", UncheckedClass::InvalidDeclaration),
        ] {
            assert!(
                unchecked
                    .iter()
                    .any(|entry| entry.key == key && entry.class == class)
            );
        }
        Ok(())
    }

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
        assert!(
            tokio_dep
                .location
                .as_ref()
                .is_some_and(check_updates_core::manifest::RequirementLocation::is_writable)
        );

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
        // The dependency-only API omits unresolved entries. Project reports use parse_all.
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
