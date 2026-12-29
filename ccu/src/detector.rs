use anyhow::{Context, Result};
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use toml::Value;

/// Detected Cargo.toml file
#[derive(Debug, Clone)]
pub struct DetectedFile {
    pub path: PathBuf,
}

/// A manifest's TOML values and original text from the same filesystem read.
#[derive(Clone)]
pub struct ManifestSnapshot {
    pub(crate) path: PathBuf,
    pub(crate) parsed: Arc<Value>,
    pub(crate) content: Arc<str>,
}

impl ManifestSnapshot {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn load(path: &Path) -> Result<Self> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read {}", path.display()))?;
        let parsed = toml::from_str(&content)
            .with_context(|| format!("Failed to parse {}", path.display()))?;
        Ok(Self {
            path: path.to_path_buf(),
            parsed: Arc::new(parsed),
            content: Arc::from(content),
        })
    }
}

fn detected_files(manifests: Vec<ManifestSnapshot>) -> Vec<DetectedFile> {
    manifests
        .into_iter()
        .map(|manifest| DetectedFile {
            path: manifest.path,
        })
        .collect()
}

/// The workspace shared by every manifest returned in a detection.
pub struct WorkspaceContext {
    pub root: PathBuf,
    pub lockfile: Option<PathBuf>,
    /// Other workspace packages can consume shared declarations even when
    /// only the requested member belongs in the report.
    pub other_manifests: Vec<ManifestSnapshot>,
}

impl WorkspaceContext {
    fn new(root: PathBuf) -> Self {
        let path = cargo_lock_at(&root);
        Self {
            root,
            other_manifests: Vec::new(),
            lockfile: path.exists().then_some(path),
        }
    }
}

fn cargo_lock_at(root: &Path) -> PathBuf {
    root.join("Cargo.lock")
}

/// Detects Cargo.toml files in a project, including workspace members
pub struct ProjectDetector {
    project_path: PathBuf,
}

impl ProjectDetector {
    pub fn new(project_path: PathBuf) -> Self {
        Self { project_path }
    }

    /// Detect all Cargo.toml files in the project (root + workspace members)
    pub fn detect(&self) -> Result<Vec<DetectedFile>> {
        let cargo_toml = self.project_path.join("Cargo.toml");
        if !cargo_toml.exists() {
            return Ok(Vec::new());
        }
        let manifest = ManifestSnapshot::load(&cargo_toml)?;
        Ok(detected_files(self.detect_from_manifest(&manifest, None)?))
    }

    /// Discover manifests and resolve the workspace root from the same local manifest.
    pub fn detect_with_workspace_root(&self) -> Result<(Vec<DetectedFile>, PathBuf)> {
        let (files, workspace) = self.detect_with_workspace()?;
        Ok((files, workspace.root))
    }

    /// Detect the manifest set and the lock shared by its workspace.
    pub fn detect_with_workspace(&self) -> Result<(Vec<DetectedFile>, WorkspaceContext)> {
        let (manifests, workspace, _) = self.detect_with_manifests()?;
        Ok((detected_files(manifests), workspace))
    }

    /// Discover manifests and retain their snapshots for dependency parsing.
    /// The workspace root snapshot can be outside the returned manifest set.
    /// It is always present when the manifest set is nonempty.
    pub fn detect_with_manifests(
        &self,
    ) -> Result<(
        Vec<ManifestSnapshot>,
        WorkspaceContext,
        Option<ManifestSnapshot>,
    )> {
        let cargo_toml = self.project_path.join("Cargo.toml");
        if !cargo_toml.exists() {
            let (root, root_manifest, _) = self.resolve_workspace_root(None);
            return Ok((Vec::new(), WorkspaceContext::new(root), root_manifest));
        }
        let manifest = ManifestSnapshot::load(&cargo_toml)?;
        let detected = self.detect_from_manifest(&manifest, None)?;
        let (root, root_manifest, mut others) = self.resolve_workspace_root(Some(&manifest));
        let mut workspace = WorkspaceContext::new(root);
        if let Some(root_manifest) = &root_manifest
            && root_manifest.path != manifest.path
            && workspace.lockfile.is_some()
        {
            // An explicit package.workspace pointer bypasses the membership walk.
            if others.is_empty() {
                let local = fs::canonicalize(&self.project_path)?.join("Cargo.toml");
                others = Self::new(workspace.root.clone())
                    .detect_from_manifest(root_manifest, Some((&local, &manifest)))?;
            }
            others.retain(|other| !Arc::ptr_eq(&other.parsed, &manifest.parsed));
            workspace.other_manifests = others;
        }
        Ok((detected, workspace, root_manifest))
    }

    fn detect_from_manifest(
        &self,
        manifest: &ManifestSnapshot,
        known_member: Option<(&Path, &ManifestSnapshot)>,
    ) -> Result<Vec<ManifestSnapshot>> {
        let mut detected = vec![manifest.clone()];
        let parsed = manifest.parsed.as_ref();
        let Some(workspace) = parsed.get("workspace").and_then(Value::as_table) else {
            return Ok(detected);
        };

        // Glob results omit a leading "./". Compare exclusions and members
        // in absolute coordinates, restoring the requested spelling below.
        let root = Self::normalize_path(&std::path::absolute(&self.project_path)?);
        let members = Self::workspace_paths(workspace.get("members"));
        let excludes = Self::workspace_paths(workspace.get("exclude"));
        let mut seen = HashSet::from([root.join("Cargo.toml")]);
        let mut pending = VecDeque::new();
        for member in &members {
            for dir in Self::expand_workspace_member(&root, member)? {
                pending.push_back((dir.join("Cargo.toml"), false));
            }
        }
        pending.extend(Self::path_dependencies(parsed, &root, &root, parsed));

        while let Some((path, is_dependency)) = pending.pop_front() {
            let path = Self::normalize_path(&path);
            // Cargo compares literal path prefixes for both exclusion and its explicit
            // member override, even when a members entry contains glob syntax.
            if excludes.iter().any(|ex| path.starts_with(root.join(ex)))
                && !members
                    .iter()
                    .any(|member| path.starts_with(root.join(member)))
            {
                continue;
            }
            if !seen.insert(path.clone()) {
                continue;
            }

            let dir = path
                .parent()
                .context("Workspace manifest has no parent directory")?;
            let mut member = match known_member {
                Some((known_path, manifest)) if known_path == path.as_path() => manifest.clone(),
                _ => ManifestSnapshot::load(&path)?,
            };
            let manifest = member.parsed.as_ref();
            let workspace_pointer = Self::workspace_pointer(manifest)
                .map(|pointer| Self::normalize_path(&dir.join(pointer)));
            if is_dependency && !dir.starts_with(&root) && workspace_pointer.as_ref() != Some(&root)
            {
                continue;
            }
            anyhow::ensure!(
                !Self::declares_workspace(manifest)
                    && workspace_pointer
                        .as_ref()
                        .is_none_or(|pointer| pointer == &root),
                "Workspace member {} declares a different workspace",
                path.display()
            );

            pending.extend(Self::path_dependencies(manifest, dir, &root, parsed));
            member.path = match path.strip_prefix(&root) {
                Ok(relative) => self.project_path.join(relative),
                Err(_) => path,
            };
            detected.push(member);
        }
        Ok(detected)
    }

    fn workspace_paths(value: Option<&Value>) -> Vec<&str> {
        value
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect()
    }

    fn expand_workspace_member(root: &Path, member: &str) -> Result<Vec<PathBuf>> {
        let literal = root.join(member);
        if !member.contains(['*', '?', '[']) {
            return Ok(vec![literal]);
        }
        // Only the member expression is glob syntax. The workspace directory is data.
        let pattern = if Path::new(member).is_absolute() {
            member.to_owned()
        } else {
            format!(
                "{}/{member}",
                glob::Pattern::escape(&root.to_string_lossy())
            )
        };
        let matches = glob::glob(&pattern)
            .with_context(|| format!("Invalid workspace member glob pattern: {member}"))?
            .collect::<Result<Vec<_>, _>>()
            .with_context(|| format!("Error reading glob matches for {member}"))?;
        if matches.is_empty() {
            return Ok(vec![literal]);
        }
        Ok(matches.into_iter().filter(|path| path.is_dir()).collect())
    }

    fn path_dependencies(
        manifest: &Value,
        manifest_dir: &Path,
        root: &Path,
        root_manifest: &Value,
    ) -> Vec<(PathBuf, bool)> {
        // A virtual manifest can supply shared declarations but has no dependencies itself.
        if manifest.get("package").is_none() && manifest.get("project").is_none() {
            return Vec::new();
        }
        let inherited = root_manifest
            .get("workspace")
            .and_then(|workspace| workspace.get("dependencies"));
        let targets = manifest.get("target").and_then(Value::as_table);
        let mut paths = Vec::new();
        for scope in std::iter::once(manifest).chain(targets.into_iter().flat_map(|t| t.values())) {
            for section in [
                "dependencies",
                "dev-dependencies",
                "dev_dependencies",
                "build-dependencies",
                "build_dependencies",
            ] {
                let Some(dependencies) = scope.get(section).and_then(Value::as_table) else {
                    continue;
                };
                for (name, spec) in dependencies {
                    let (spec, base) =
                        if spec.get("workspace").and_then(Value::as_bool) == Some(true) {
                            (inherited.and_then(|deps| deps.get(name)), root)
                        } else {
                            (Some(spec), manifest_dir)
                        };
                    if let Some(path) = spec
                        .and_then(|spec| spec.get("path"))
                        .and_then(Value::as_str)
                    {
                        paths.push((base.join(path).join("Cargo.toml"), true));
                    }
                }
            }
        }
        paths
    }

    // Cargo normalizes dot components lexically when identifying members.
    fn normalize_path(path: &Path) -> PathBuf {
        let mut normalized = PathBuf::new();
        for component in path.components() {
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    normalized.pop();
                }
                _ => normalized.push(component),
            }
        }
        normalized
    }

    fn workspace_pointer(parsed: &Value) -> Option<&str> {
        parsed
            .get("package")
            .or_else(|| parsed.get("project"))
            .and_then(|package| package.get("workspace"))
            .and_then(Value::as_str)
    }

    fn declares_workspace(parsed: &Value) -> bool {
        parsed.get("workspace").and_then(|v| v.as_table()).is_some()
    }

    /// Resolve the Cargo workspace root that governs `project_path`.
    ///
    /// Cargo resolves `[workspace.dependencies]` and `Cargo.lock` from the workspace root,
    /// not from the directory the command was run in. Running against a member crate
    /// (`ccu ccu/`) must therefore still find the root manifest, otherwise every
    /// `.workspace = true` dependency resolves to nothing and no installed versions are
    /// available to compare against.
    ///
    /// Resolution order:
    /// 1. an explicit `package.workspace = "<path>"` pointer in the local manifest,
    /// 2. the nearest ancestor manifest with a `[workspace]` table that actually claims
    ///    this directory as a member,
    /// 3. `project_path` itself, when nothing above applies.
    pub fn workspace_root(&self) -> PathBuf {
        let manifest = ManifestSnapshot::load(&self.project_path.join("Cargo.toml")).ok();
        self.resolve_workspace_root(manifest.as_ref()).0
    }

    fn resolve_workspace_root(
        &self,
        local: Option<&ManifestSnapshot>,
    ) -> (PathBuf, Option<ManifestSnapshot>, Vec<ManifestSnapshot>) {
        let parsed = local.map(|manifest| manifest.parsed.as_ref());
        if parsed.is_some_and(Self::declares_workspace) {
            return (self.project_path.clone(), local.cloned(), Vec::new());
        }

        let start =
            fs::canonicalize(&self.project_path).unwrap_or_else(|_| self.project_path.clone());

        // Explicit `package.workspace` pointer wins over the upward walk.
        let explicit_root = parsed.and_then(Self::workspace_pointer);
        let rejected_root = if let Some(rel) = explicit_root {
            let candidate = start.join(rel);
            let candidate = fs::canonicalize(&candidate).unwrap_or(candidate);
            if candidate != start
                && let Ok(manifest) = ManifestSnapshot::load(&candidate.join("Cargo.toml"))
                && Self::declares_workspace(&manifest.parsed)
            {
                return (candidate, Some(manifest), Vec::new());
            }
            Some(candidate)
        } else {
            None
        };

        let local_manifest = start.join("Cargo.toml");
        let known_member = local.map(|manifest| (local_manifest.as_path(), manifest));
        // Walk upward for the nearest workspace root that claims us.
        for ancestor in start.ancestors().skip(1) {
            if Some(ancestor) == rejected_root.as_deref() {
                continue;
            }
            let candidate = ancestor.join("Cargo.toml");
            let Ok(manifest) = ManifestSnapshot::load(&candidate) else {
                continue;
            };
            if Self::declares_workspace(&manifest.parsed)
                && let Ok(detected) =
                    Self::new(ancestor.to_path_buf()).detect_from_manifest(&manifest, known_member)
                && detected.iter().any(|d| {
                    d.path == local_manifest
                        || fs::canonicalize(&d.path).is_ok_and(|path| path == local_manifest)
                })
            {
                return (ancestor.to_path_buf(), Some(manifest), detected);
            }
        }

        (self.project_path.clone(), local.cloned(), Vec::new())
    }

    /// Get path to Cargo.lock (at the workspace root, see `workspace_root`).
    pub fn lockfile_path(&self) -> PathBuf {
        cargo_lock_at(&self.workspace_root())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn create_cargo_toml(dir: &std::path::Path, content: &str) {
        fs::write(dir.join("Cargo.toml"), content).expect("write Cargo.toml");
    }

    #[test]
    fn test_detect_no_cargo_toml() -> Result<()> {
        let tmp = TempDir::new()?;
        let detector = ProjectDetector::new(tmp.path().to_path_buf());
        let detected = detector.detect()?;
        assert!(detected.is_empty());
        Ok(())
    }

    #[test]
    fn test_detect_single_crate() -> Result<()> {
        let tmp = TempDir::new()?;
        create_cargo_toml(
            tmp.path(),
            "[package]\nname = \"foo\"\nversion = \"0.1.0\"\n",
        );
        let detector = ProjectDetector::new(tmp.path().to_path_buf());
        let detected = detector.detect()?;
        assert_eq!(detected.len(), 1);
        Ok(())
    }

    #[test]
    fn test_detect_workspace_members() -> Result<()> {
        let tmp = TempDir::new()?;
        create_cargo_toml(
            tmp.path(),
            "[workspace]\nmembers = [\"crate-a\", \"crate-b\"]\n",
        );
        fs::create_dir(tmp.path().join("crate-a"))?;
        create_cargo_toml(
            &tmp.path().join("crate-a"),
            "[package]\nname = \"crate-a\"\n",
        );
        fs::create_dir(tmp.path().join("crate-b"))?;
        create_cargo_toml(
            &tmp.path().join("crate-b"),
            "[package]\nname = \"crate-b\"\n",
        );

        let detector = ProjectDetector::new(tmp.path().to_path_buf());
        let detected = detector.detect()?;
        assert_eq!(detected.len(), 3); // root + 2 members
        Ok(())
    }

    #[test]
    fn test_detect_workspace_glob_pattern() -> Result<()> {
        let tmp = TempDir::new()?;
        create_cargo_toml(tmp.path(), "[workspace]\nmembers = [\"crates/*\"]\n");
        let crates_dir = tmp.path().join("crates");
        fs::create_dir(&crates_dir)?;
        fs::create_dir(crates_dir.join("foo"))?;
        create_cargo_toml(&crates_dir.join("foo"), "[package]\nname = \"foo\"\n");
        fs::create_dir(crates_dir.join("bar"))?;
        create_cargo_toml(&crates_dir.join("bar"), "[package]\nname = \"bar\"\n");

        let detector = ProjectDetector::new(tmp.path().to_path_buf());
        let detected = detector.detect()?;
        assert_eq!(detected.len(), 3); // root + 2 glob matches
        Ok(())
    }

    #[test]
    fn test_literal_member_overrides_exact_exclude() -> Result<()> {
        let tmp = TempDir::new()?;
        create_cargo_toml(
            tmp.path(),
            "[workspace]\nmembers = [\"crate-a\", \"crate-b\"]\nexclude = [\"crate-b\"]\n",
        );
        fs::create_dir(tmp.path().join("crate-a"))?;
        create_cargo_toml(
            &tmp.path().join("crate-a"),
            "[package]\nname = \"crate-a\"\n",
        );
        fs::create_dir(tmp.path().join("crate-b"))?;
        create_cargo_toml(
            &tmp.path().join("crate-b"),
            "[package]\nname = \"crate-b\"\n",
        );

        let detector = ProjectDetector::new(tmp.path().to_path_buf());
        let detected = detector.detect()?;
        assert_eq!(detected.len(), 3); // Both literal members override exclusions.
        Ok(())
    }

    #[test]
    fn test_exclude_covers_subtree() -> Result<()> {
        let tmp = TempDir::new()?;
        create_cargo_toml(
            tmp.path(),
            "[workspace]\nmembers = [\"vendor/foo\", \"vendored\"]\nexclude = [\"vendor\"]\n",
        );
        let vendor_foo = tmp.path().join("vendor").join("foo");
        fs::create_dir_all(&vendor_foo)?;
        create_cargo_toml(&vendor_foo, "[package]\nname = \"foo\"\n");
        fs::create_dir(tmp.path().join("vendored"))?;
        create_cargo_toml(
            &tmp.path().join("vendored"),
            "[package]\nname = \"vendored\"\n",
        );

        let detector = ProjectDetector::new(tmp.path().to_path_buf());
        let detected = detector.detect()?;
        assert!(
            detected
                .iter()
                .any(|file| file.path == vendor_foo.join("Cargo.toml"))
        );

        // A wildcard member entry does not override a literal exclusion.
        create_cargo_toml(
            tmp.path(),
            "[workspace]\nmembers = [\"vendor/*\", \"vendored\"]\nexclude = [\"vendor\"]\n",
        );
        let detected = detector.detect()?;
        assert_eq!(detected.len(), 2);
        assert!(
            detected
                .iter()
                .any(|file| file.path == tmp.path().join("vendored/Cargo.toml"))
        );
        Ok(())
    }

    #[test]
    fn test_glob_metacharacters_in_project_path_are_literal() -> Result<()> {
        let tmp = TempDir::new()?;
        // A project directory whose name contains glob syntax the user did not intend.
        let root = tmp.path().join("pro[ject]*");
        fs::create_dir(&root)?;
        create_cargo_toml(&root, "[workspace]\nmembers = [\"crates/*\"]\n");
        let crates = root.join("crates");
        fs::create_dir(&crates)?;
        fs::create_dir(crates.join("foo"))?;
        create_cargo_toml(&crates.join("foo"), "[package]\nname = \"foo\"\n");

        let detector = ProjectDetector::new(root);
        let detected = detector.detect()?;
        assert_eq!(
            detected.len(),
            2,
            "detected: {:?}",
            detected.iter().map(|d| &d.path).collect::<Vec<_>>()
        );
        Ok(())
    }

    #[test]
    fn test_workspace_root_found_from_member() -> Result<()> {
        let tmp = TempDir::new()?;
        let root = fs::canonicalize(tmp.path())?;
        create_cargo_toml(&root, "[workspace]\nmembers = [\"ccu\"]\n");
        fs::write(root.join("Cargo.lock"), "version = 3\n")?;
        let member = root.join("ccu");
        fs::create_dir(&member)?;
        create_cargo_toml(&member, "[package]\nname = \"ccu\"\n");

        let detector = ProjectDetector::new(member.clone());
        assert_eq!(detector.workspace_root(), root);
        assert_eq!(detector.lockfile_path(), root.join("Cargo.lock"));

        // Detection itself stays scoped to the member the user pointed at.
        assert_eq!(detector.detect()?.len(), 1);
        fs::write(member.join("Cargo.lock"), "version = 3\n")?;
        let (detected, workspace) = detector.detect_with_workspace()?;
        assert_eq!(workspace.root, root);
        assert_eq!(workspace.lockfile, Some(root.join("Cargo.lock")));
        assert_eq!(detected.len(), 1);
        assert_eq!(detected[0].path, member.join("Cargo.toml"));

        fs::remove_file(root.join("Cargo.lock"))?;
        let (_, workspace) = detector.detect_with_workspace()?;
        assert!(workspace.lockfile.is_none());
        Ok(())
    }

    #[test]
    fn test_workspace_root_of_root_is_itself() -> Result<()> {
        let tmp = TempDir::new()?;
        create_cargo_toml(tmp.path(), "[workspace]\nmembers = [\"a\"]\n");
        let detector = ProjectDetector::new(tmp.path().to_path_buf());
        assert_eq!(detector.workspace_root(), tmp.path());
        Ok(())
    }

    #[test]
    fn test_workspace_root_ignores_unrelated_parent_workspace() -> Result<()> {
        let tmp = TempDir::new()?;
        let root = fs::canonicalize(tmp.path())?;
        // A parent workspace that does not claim `standalone`.
        create_cargo_toml(&root, "[workspace]\nmembers = [\"a\"]\n");
        fs::create_dir(root.join("a"))?;
        create_cargo_toml(&root.join("a"), "[package]\nname = \"a\"\n");

        let standalone = root.join("standalone");
        fs::create_dir(&standalone)?;
        create_cargo_toml(&standalone, "[package]\nname = \"standalone\"\n");

        let detector = ProjectDetector::new(standalone.clone());
        assert_eq!(detector.workspace_root(), standalone);
        Ok(())
    }

    #[test]
    fn test_bare_workspace_ignores_unreferenced_manifests() -> Result<()> {
        let tmp = TempDir::new()?;
        create_cargo_toml(tmp.path(), "[workspace]\nresolver = \"2\"\n");
        let nested = tmp.path().join("nested");
        fs::create_dir(&nested)?;
        create_cargo_toml(&nested, "[workspace]\n");
        let broken_fixture = tmp.path().join("fixture");
        fs::create_dir(&broken_fixture)?;
        create_cargo_toml(&broken_fixture, "[invalid");

        let detected = ProjectDetector::new(tmp.path().to_path_buf()).detect()?;
        assert_eq!(detected.len(), 1);
        assert_eq!(detected[0].path, tmp.path().join("Cargo.toml"));
        Ok(())
    }

    #[test]
    fn test_workspace_follows_transitive_path_dependencies() -> Result<()> {
        let tmp = TempDir::new()?;
        let root = fs::canonicalize(tmp.path())?;
        create_cargo_toml(
            &root,
            r#"[workspace]
members = ["crates/*", "crates/app", "./crates/app"]
exclude = ["support/*", "vendor"]

[workspace.dependencies]
helper = { path = "support/helper" }
unused = { path = "unused" }
"#,
        );
        let app = root.join("crates/app");
        fs::create_dir_all(&app)?;
        create_cargo_toml(
            &app,
            r#"[package]
name = "app"
[target.'cfg(unix)'.build-dependencies]
helper.workspace = true
"#,
        );
        let helper = root.join("support/helper");
        fs::create_dir_all(&helper)?;
        create_cargo_toml(
            &helper,
            r#"[package]
name = "helper"
[dev-dependencies]
leaf = { path = "../leaf" }
vendor = { path = "../../vendor/broken" }
"#,
        );
        let leaf = root.join("support/leaf");
        fs::create_dir(&leaf)?;
        create_cargo_toml(&leaf, "[package]\nname = \"leaf\"\n");

        let detector = ProjectDetector::new(root.clone());
        let detected = detector.detect()?;
        assert_eq!(
            detected
                .into_iter()
                .map(|file| file.path)
                .collect::<Vec<_>>(),
            [
                root.join("Cargo.toml"),
                app.join("Cargo.toml"),
                helper.join("Cargo.toml"),
                leaf.join("Cargo.toml"),
            ]
        );

        let detector = ProjectDetector::new(leaf.clone());
        let (detected, workspace_root) = detector.detect_with_workspace_root()?;
        assert_eq!(workspace_root, root);
        assert_eq!(detected.len(), 1);
        assert_eq!(detected[0].path, leaf.join("Cargo.toml"));
        assert_eq!(detector.lockfile_path(), root.join("Cargo.lock"));
        Ok(())
    }

    #[test]
    fn test_bare_package_workspace_follows_gitignored_path_dependency() -> Result<()> {
        let tmp = TempDir::new()?;
        fs::create_dir(tmp.path().join(".git"))?;
        fs::write(tmp.path().join(".gitignore"), "vendor/\n")?;
        create_cargo_toml(
            tmp.path(),
            r#"[package]
name = "root"
[workspace]
[dependencies]
local = { path = "vendor/local" }
"#,
        );
        let local = tmp.path().join("vendor/local");
        fs::create_dir_all(&local)?;
        create_cargo_toml(&local, "[package]\nname = \"local\"\n");

        let detector = ProjectDetector::new(tmp.path().to_path_buf());
        let detected = detector.detect()?;
        assert_eq!(detected.len(), 2);
        assert_eq!(detected[1].path, local.join("Cargo.toml"));
        Ok(())
    }
}
