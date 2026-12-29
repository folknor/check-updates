use anyhow::Context;
use check_updates_core::installed::UnknownReason;
use std::fs;
use std::path::{Path, PathBuf};

/// Lock filenames accepted by generic library discovery, in preference order.
///
/// `uv.lock`, `poetry.lock`, `pdm.lock` and `pylock.toml` are TOML with a
/// package array; `conda-lock.yml` and `conda-lock.yaml` are YAML;
/// `requirements.lock` (rye, pip-compile) is a pinned requirements file.
pub(crate) const LOCK_FILES: [&str; 7] = [
    "uv.lock",
    "poetry.lock",
    "pdm.lock",
    "pylock.toml",
    "requirements.lock",
    "conda-lock.yml",
    "conda-lock.yaml",
];

/// How deep below the project root `locate_lock` looks for a lock file when
/// the root itself has none. Two levels covers the common `src/`, `backend/`,
/// `packages/<member>/` layouts without walking a whole virtualenv.
const MAX_SEARCH_DEPTH: usize = 2;

/// Directory names never worth descending into while looking for a lock file.
const SKIP_DIRS: [&str; 10] = [
    ".git",
    ".venv",
    "venv",
    "env",
    "node_modules",
    "site-packages",
    "__pycache__",
    ".tox",
    ".mypy_cache",
    "target",
];

/// Detected package manager type
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PackageManager {
    Pip,
    Uv,
    Poetry,
    Pdm,
    Conda,
}

impl PackageManager {
    fn lock_names(&self) -> &'static [&'static str] {
        match self {
            Self::Pip => &["requirements.lock"],
            Self::Uv => &["uv.lock"],
            Self::Poetry => &["poetry.lock"],
            Self::Pdm => &["pdm.lock"],
            Self::Conda => &["conda-lock.yml", "conda-lock.yaml"],
        }
    }
}

impl std::fmt::Display for PackageManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PackageManager::Pip => write!(f, "pip"),
            PackageManager::Uv => write!(f, "uv"),
            PackageManager::Poetry => write!(f, "poetry"),
            PackageManager::Pdm => write!(f, "pdm"),
            PackageManager::Conda => write!(f, "conda"),
        }
    }
}

/// Information about detected dependency files
#[derive(Debug, Clone)]
pub struct DetectedFile {
    pub path: PathBuf,
    pub package_manager: PackageManager,
    pub baseline: ManifestBaseline,
}

/// How a manifest establishes its installed dependency versions.
#[derive(Debug, Clone)]
pub enum ManifestBaseline {
    Locked(PathBuf),
    Unlocked(Result<(), UnknownReason>),
    Unknown(UnknownReason),
}

/// Detects package managers and dependency files in a project
pub struct ProjectDetector {
    project_path: PathBuf,
}

impl ProjectDetector {
    pub fn new(project_path: PathBuf) -> Self {
        Self { project_path }
    }

    fn manifest(
        &self,
        path: PathBuf,
        package_manager: PackageManager,
        lock: Option<PathBuf>,
    ) -> DetectedFile {
        let baseline = match lock {
            Some(path) => ManifestBaseline::Locked(path),
            None => match Self::locate_lock(&self.project_path, &["pylock.toml"]) {
                Some(lock) => ManifestBaseline::Unknown(UnknownReason::UnclearOwnership(format!(
                    "cannot establish whether {} governs {}",
                    lock.display(),
                    path.display(),
                ))),
                None => ManifestBaseline::Unlocked(check_unlocked_redirection(&self.project_path)),
            },
        };
        DetectedFile {
            path,
            package_manager,
            baseline,
        }
    }

    /// Detect all dependency files in the project
    ///
    /// Discovery is deliberately non-recursive: it looks only at the top level
    /// of `project_path`.
    pub fn detect(&self) -> anyhow::Result<Vec<DetectedFile>> {
        let (files, unreadable_pyproject) = self.detect_with_diagnostics();
        match unreadable_pyproject {
            Some(error) => Err(error),
            None => Ok(files),
        }
    }

    /// Return parseable candidates alongside any pyproject read failure.
    pub fn detect_with_diagnostics(&self) -> (Vec<DetectedFile>, Option<anyhow::Error>) {
        let mut detected_files = Vec::new();
        let mut unreadable_pyproject = None;

        // Manager selection determines the lock and sync advice. A plain
        // setuptools or dependency-groups manifest still reaches the parser.
        let pyproject_path = self.project_path.join("pyproject.toml");
        let pyproject = match fs::metadata(&pyproject_path) {
            Ok(metadata) if metadata.is_file() => pyproject_context(&pyproject_path).map(Some),
            Ok(_) => Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        };
        match pyproject.with_context(|| format!("could not read {}", pyproject_path.display())) {
            Ok(Some((pm, governing))) => detected_files.push(match governing {
                Governing::Lock(lock) => self.manifest(pyproject_path, pm, lock),
                Governing::WorkspaceMember { root } => DetectedFile {
                    baseline: workspace_member_baseline(&self.project_path, &root),
                    path: pyproject_path,
                    package_manager: pm,
                },
                Governing::Unknown(reason) => DetectedFile {
                    path: pyproject_path,
                    package_manager: pm,
                    baseline: ManifestBaseline::Unknown(reason),
                },
            }),
            Ok(None) => {}
            Err(error) => unreadable_pyproject = Some(error),
        }

        // requirements*.txt (pip). `read_dir` yields entries in unspecified
        // order, so collect and sort: the output table order and which
        // duplicate definition wins downstream must not vary between runs.
        match fs::read_dir(&self.project_path) {
            Ok(entries) => {
                let mut requirement_files: Vec<PathBuf> = Vec::new();
                for entry in entries.flatten() {
                    let path = entry.path();
                    if Self::is_requirements_file(&path) {
                        requirement_files.push(path);
                    }
                }
                requirement_files.sort();
                if !requirement_files.is_empty() {
                    let manager = PackageManager::Pip;
                    let lock = Self::locate_lock(&self.project_path, manager.lock_names());
                    for path in requirement_files {
                        detected_files.push(self.manifest(path, manager.clone(), lock.clone()));
                    }
                }
            }
            Err(err) => {
                eprintln!(
                    "warning: could not list {}: {err}",
                    self.project_path.display()
                );
            }
        }

        // Conda environment files.
        for filename in &["environment.yml", "environment.yaml"] {
            let conda_path = self.project_path.join(filename);
            if conda_path.is_file() {
                let manager = PackageManager::Conda;
                let lock = Self::locate_lock(&self.project_path, manager.lock_names());
                detected_files.push(self.manifest(conda_path, manager, lock));
            }
        }

        (detected_files, unreadable_pyproject)
    }

    /// Additional manifest names that mark an independent Python project.
    /// Even unsupported manifests such as Pipfile mark a lock search boundary.
    const MANIFESTS: [&'static str; 6] = [
        "pyproject.toml",
        "setup.py",
        "setup.cfg",
        "Pipfile",
        "environment.yml",
        "environment.yaml",
    ];

    /// True for a `requirements*.txt` file.
    fn is_requirements_file(path: &Path) -> bool {
        path.file_name().is_some_and(|name| {
            let name = name.to_string_lossy();
            name.starts_with("requirements") && name.ends_with(".txt") && path.is_file()
        })
    }

    /// Check whether a subdirectory has its own Python project.
    fn has_manifest(dir: &Path) -> bool {
        if Self::MANIFESTS.iter().any(|m| dir.join(m).is_file()) {
            return true;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return false;
        };
        entries
            .flatten()
            .any(|entry| Self::is_requirements_file(&entry.path()))
    }

    /// Find an eligible lock beside a manifest or in a layout subdirectory.
    pub(crate) fn locate_lock(dir: &Path, filenames: &[&str]) -> Option<PathBuf> {
        Self::lock_at(dir, dir, filenames)
            .or_else(|| Self::locate_below(dir, dir, filenames, MAX_SEARCH_DEPTH))
    }

    fn lock_at(root: &Path, dir: &Path, filenames: &[&str]) -> Option<PathBuf> {
        filenames
            .iter()
            .map(|name| dir.join(name))
            .find(|path| lock_within(root, path) && path.is_file())
    }

    /// Prefer the nearest eligible directory, then directory name and file order.
    fn locate_below(root: &Path, dir: &Path, filenames: &[&str], depth: usize) -> Option<PathBuf> {
        if depth == 0 {
            return None;
        }
        let mut subdirs = Vec::new();
        let entries = fs::read_dir(dir).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            // Search physical layout directories. A directory link can
            // cross the project boundary or bypass a nested manifest.
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with('.') || SKIP_DIRS.contains(&name) {
                continue;
            }
            // A directory with its own manifest is a separate distribution.
            // Its lock file answers a question about *its* dependencies, not
            // the ones pcu is checking.
            if Self::has_manifest(&path) {
                continue;
            }
            subdirs.push(path);
        }
        subdirs.sort();

        for subdir in &subdirs {
            if let Some(path) = Self::lock_at(root, subdir, filenames) {
                return Some(path);
            }
        }
        for subdir in &subdirs {
            if let Some(found) = Self::locate_below(root, subdir, filenames, depth - 1) {
                return Some(found);
            }
        }
        None
    }
}

// Keep the original lock name for format selection even for an in-tree link.
fn lock_within(root: &Path, path: &Path) -> bool {
    match path.canonicalize() {
        Ok(target) => root
            .canonicalize()
            .is_ok_and(|root| target.starts_with(root)),
        Err(_) => false,
    }
}

/// Identify the manager for a pyproject's governing lock and sync advice.
///
/// Tool tables are read through a real TOML parse rather than substring search,
/// so `[tool.poetry.dependencies]` with no bare `[tool.poetry]` header counts,
/// `[tool.pdm.dev-dependencies]` counts, and the words `[tool.poetry]` inside a
/// comment or a string do not.
///
/// Precedence: an explicit tool table beats a lock file, because the lock file
/// may be a leftover from a manager the project has since migrated away from.
///
/// `Err` is returned only when the file cannot be read; a *syntactically*
/// invalid file still gets a label, since the dependency parser reports the
/// syntax error with better context than the detector could.
pub fn classify_pyproject(pyproject_path: &Path) -> anyhow::Result<PackageManager> {
    pyproject_context(pyproject_path).map(|(manager, _)| manager)
}

/// uv resolves relative environment overrides from the workspace root,
/// even when the member has its own .venv and the workspace has no lock.
pub(crate) fn project_environment(project: &Path, uv_override: Option<&Path>) -> PathBuf {
    let location = uv_override.unwrap_or_else(|| Path::new(".venv"));
    match pyproject_context(&project.join("pyproject.toml")) {
        Ok((PackageManager::Uv, Governing::WorkspaceMember { root })) => root.join(location),
        Ok((PackageManager::Uv, Governing::Lock(_))) => project.join(location),
        _ => project.join(".venv"),
    }
}

/// What governs a pyproject's installed versions.
enum Governing {
    /// The manifest's own lock, if one was found.
    Lock(Option<PathBuf>),
    /// A member of the uv workspace rooted at `root`, whose lock is the root's.
    WorkspaceMember { root: PathBuf },
    /// Workspace discovery could not be completed.
    Unknown(UnknownReason),
}

fn pyproject_context(pyproject_path: &Path) -> anyhow::Result<(PackageManager, Governing)> {
    let contents = fs::read_to_string(pyproject_path)?;
    let dir = pyproject_path.parent().unwrap_or(Path::new("."));

    // Note: `contents.parse::<toml::Value>()` is NOT the same thing as parsing a
    // document - toml 1.x implements `FromStr for Value` in terms of the *value*
    // deserializer, so a whole manifest parses as a bare value (and
    // `[tool.poetry]` comes back as an array). Deserialize a `toml::Table`.
    let tool_table = toml::from_str::<toml::Table>(&contents)
        .ok()
        .and_then(|doc| doc.get("tool").and_then(toml::Value::as_table).cloned());
    let has_tool = |tool: &str| {
        tool_table
            .as_ref()
            .is_some_and(|table| table.contains_key(tool))
    };

    // Workspace membership is explicit uv configuration in an ancestor, so it
    // is decided before incidental lock discovery. uv itself ignores a lock
    // inside a member. Explicit Poetry and PDM tables still take precedence.
    match uv_workspace(dir, tool_table.as_ref()) {
        Ok(Some((root, _))) => {
            return Ok((PackageManager::Uv, Governing::WorkspaceMember { root }));
        }
        Ok(None) => {}
        Err(reason) => return Ok((PackageManager::Uv, Governing::Unknown(reason))),
    }

    let managers = [
        ("poetry", PackageManager::Poetry),
        ("pdm", PackageManager::Pdm),
        ("uv", PackageManager::Uv),
    ];

    for (tool, manager) in &managers {
        if has_tool(tool) {
            let lock = ProjectDetector::locate_lock(dir, manager.lock_names());
            return Ok((manager.clone(), Governing::Lock(lock)));
        }
    }

    for (_, manager) in &managers {
        if let Some(lock) = ProjectDetector::lock_at(dir, dir, manager.lock_names()) {
            return Ok((manager.clone(), Governing::Lock(Some(lock))));
        }
    }

    let names: Vec<_> = managers
        .iter()
        .flat_map(|(_, manager)| manager.lock_names())
        .copied()
        .collect();
    if let Some(lock) = ProjectDetector::locate_below(dir, dir, &names, MAX_SEARCH_DEPTH)
        && let Some((_, manager)) = managers
            .into_iter()
            .find(|(_, manager)| manager.lock_names().iter().any(|name| lock.ends_with(name)))
    {
        return Ok((manager, Governing::Lock(Some(lock))));
    }

    // Keep the uv sync suggestion for an unmarked pyproject without a manager lock.
    Ok((PackageManager::Uv, Governing::Lock(None)))
}

/// The uv workspace whose root governs the pyproject in `dir`, given that
/// manifest's `tool` table: the root directory and the root manifest's
/// document. A manifest with a Poetry or PDM table belongs to that manager,
/// never to an enclosing uv workspace. The detector and the pyproject parser
/// both decide membership here, so locks and sources follow one rule.
pub(crate) fn uv_workspace(
    dir: &Path,
    tool: Option<&toml::Table>,
) -> Result<Option<(PathBuf, toml::Table)>, UnknownReason> {
    if tool.is_some_and(|tool| tool.contains_key("poetry") || tool.contains_key("pdm")) {
        return Ok(None);
    }
    uv_workspace_root(dir, tool.and_then(|tool| tool.get("uv")))
}

/// Find the root of the uv workspace that `dir` is a member of, the way uv
/// does: the first ancestor directory holding a `pyproject.toml` decides. If
/// that manifest declares `[tool.uv.workspace]` whose `members` include `dir`
/// and whose `exclude` does not, it is the root; any other manifest ends the
/// search with no workspace. A manifest that declares its own workspace or
/// opts out with `tool.uv.managed = false` has no enclosing workspace.
fn uv_workspace_root(
    dir: &Path,
    uv: Option<&toml::Value>,
) -> Result<Option<(PathBuf, toml::Table)>, UnknownReason> {
    if uv.is_some_and(|uv| {
        uv.get("workspace").is_some()
            || uv.get("managed").and_then(toml::Value::as_bool) == Some(false)
    }) {
        return Ok(None);
    }
    let unclear = |path: &Path, error: String| {
        UnknownReason::UnclearOwnership(format!(
            "could not read {} to check for an enclosing uv workspace: {error}",
            path.display()
        ))
    };
    // Canonical, so a relative project path such as `.` still has ancestors.
    let member = dir
        .canonicalize()
        .map_err(|error| unclear(dir, error.to_string()))?;
    for ancestor in member.ancestors().skip(1) {
        let manifest = ancestor.join("pyproject.toml");
        match fs::metadata(&manifest) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(unclear(&manifest, error.to_string())),
        }
        let content =
            fs::read_to_string(&manifest).map_err(|error| unclear(&manifest, error.to_string()))?;
        let document = toml::from_str::<toml::Table>(&content)
            .map_err(|error| unclear(&manifest, error.to_string()))?;
        let Some(workspace) = document
            .get("tool")
            .and_then(|tool| tool.get("uv"))
            .and_then(|uv| uv.get("workspace"))
        else {
            return Ok(None);
        };
        // uv joins each glob onto the workspace root and normalizes the
        // result lexically, so `./packages/*` and absolute globs both work.
        // Only the glob is pattern syntax; the root directory is data.
        let patterns = |key: &str| -> Result<Vec<glob::Pattern>, UnknownReason> {
            let Some(value) = workspace.get(key) else {
                return Ok(Vec::new());
            };
            let invalid =
                |detail: String| unclear(&manifest, format!("tool.uv.workspace.{key} {detail}"));
            value
                .as_array()
                .ok_or_else(|| invalid("is not an array".to_string()))?
                .iter()
                .map(|entry| {
                    let pattern = entry
                        .as_str()
                        .ok_or_else(|| invalid(format!("has a non-string entry {entry}")))?;
                    let absolute = normalize_lexically(&ancestor.join(pattern));
                    let root = normalize_lexically(ancestor);
                    let text = match absolute.strip_prefix(&root) {
                        Ok(rest) => format!(
                            "{}/{}",
                            glob::Pattern::escape(&root.to_string_lossy()),
                            rest.to_string_lossy()
                        ),
                        Err(_) => absolute.to_string_lossy().into_owned(),
                    };
                    glob::Pattern::new(&text)
                        .map_err(|error| invalid(format!("has an invalid glob {pattern}: {error}")))
                })
                .collect()
        };
        // uv matches members with literal separators, and exclusions with
        // the default options.
        let literal = glob::MatchOptions {
            require_literal_separator: true,
            ..glob::MatchOptions::new()
        };
        let included = patterns("members")?
            .iter()
            .any(|pattern| pattern.matches_path_with(&member, literal));
        let excluded = patterns("exclude")?
            .iter()
            .any(|pattern| pattern.matches_path(&member));
        return Ok((included && !excluded).then(|| (ancestor.to_path_buf(), document.clone())));
    }
    Ok(None)
}

/// Remove `.` components and resolve `..` against the preceding component
/// without touching the filesystem.
fn normalize_lexically(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other),
        }
    }
    normalized
}

/// A workspace member uses the root's lock. Without one, its declared floors
/// stand unless uv settings redirect resolution: the member's own sources, or
/// the root's sources, overrides and constraints. uv reads overrides and
/// constraints only from the root, and reads no `uv.toml` inside a member.
fn workspace_member_baseline(member: &Path, root: &Path) -> ManifestBaseline {
    // Only an absent lock means unlocked. A lock that exists but cannot be
    // read stays governing, so the reader reports it as unreadable.
    let lock = root.join("uv.lock");
    match fs::symlink_metadata(&lock) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Ok(metadata) if metadata.is_symlink() && !lock_within(root, &lock) => {
            return ManifestBaseline::Unknown(UnknownReason::UnreadableLock(format!(
                "{} does not resolve within the workspace",
                lock.display()
            )));
        }
        _ => return ManifestBaseline::Locked(lock),
    }
    ManifestBaseline::Unlocked(
        uv_redirection(&member.join("pyproject.toml"), &["sources"])
            .and_then(|()| uv_redirection(&root.join("pyproject.toml"), &REDIRECTING_UV_KEYS)),
    )
}

const REDIRECTING_UV_KEYS: [&str; 3] = [
    "sources",
    "override-dependencies",
    "constraint-dependencies",
];

/// Check whether a declared floor can stand in for an unlocked version.
/// Index routing is separate. The pyproject parser's UvContext checks the
/// governing uv.toml even without a lock, before any PyPI query.
pub fn check_unlocked_redirection(project: &Path) -> Result<(), UnknownReason> {
    for filename in ["pyproject.toml", "uv.toml"] {
        uv_redirection(&project.join(filename), &REDIRECTING_UV_KEYS)?;
    }
    Ok(())
}

/// Report the first of `keys` set in the uv settings of `path`, which is
/// either a `pyproject.toml` (read under `tool.uv`) or a `uv.toml`.
fn uv_redirection(path: &Path, keys: &[&str]) -> Result<(), UnknownReason> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(UnknownReason::UnclearOwnership(format!(
                "could not read {} to check for resolution settings: {error}",
                path.display()
            )));
        }
    };
    let config = toml::from_str::<toml::Value>(&content).map_err(|error| {
        UnknownReason::UnclearOwnership(format!(
            "could not parse {} to check for resolution settings: {error}",
            path.display()
        ))
    })?;
    let uv = if path.ends_with("pyproject.toml") {
        config.get("tool").and_then(|tool| tool.get("uv"))
    } else {
        Some(&config)
    };
    for key in keys {
        if uv.and_then(|uv| uv.get(*key)).is_some() {
            return Err(UnknownReason::Redirected(format!(
                "{} sets {key}, which may change unlocked dependency resolution",
                path.display()
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[cfg(unix)]
    #[test]
    fn lock_search_stays_in_the_project() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir_in(".").unwrap();
        let other = tempfile::tempdir_in(".").unwrap();
        let outside = other.path().canonicalize().unwrap();
        fs::write(outside.join("uv.lock"), "").unwrap();
        symlink(&outside, root.path().join("layout")).unwrap();
        symlink(outside.join("uv.lock"), root.path().join("uv.lock")).unwrap();
        assert!(ProjectDetector::locate_lock(root.path(), &LOCK_FILES).is_none());
        fs::write(root.path().join("pins"), "").unwrap();
        let alias = root.path().join("poetry.lock");
        symlink("pins", &alias).unwrap();
        assert_eq!(
            ProjectDetector::locate_lock(root.path(), &LOCK_FILES),
            Some(alias)
        );
        assert!(matches!(
            workspace_member_baseline(&root.path().join("member"), root.path()),
            ManifestBaseline::Unknown(UnknownReason::UnreadableLock(_))
        ));
    }

    #[test]
    fn test_detect_pip_requirements() {
        let temp_dir = TempDir::new().unwrap();
        let req_path = temp_dir.path().join("requirements.txt");
        fs::write(&req_path, "requests==2.28.0\n").unwrap();

        let detector = ProjectDetector::new(temp_dir.path().to_path_buf());
        let detected = detector.detect().unwrap();

        assert_eq!(detected.len(), 1);
        assert_eq!(detected[0].package_manager, PackageManager::Pip);
        assert_eq!(detected[0].path, req_path);
    }

    #[test]
    fn test_detect_multiple_requirements() {
        let temp_dir = TempDir::new().unwrap();
        let req_path = temp_dir.path().join("requirements.txt");
        let req_dev_path = temp_dir.path().join("requirements-dev.txt");
        fs::write(&req_path, "requests==2.28.0\n").unwrap();
        fs::write(&req_dev_path, "pytest==7.0.0\n").unwrap();

        let detector = ProjectDetector::new(temp_dir.path().to_path_buf());
        let detected = detector.detect().unwrap();

        assert_eq!(detected.len(), 2);
        assert!(
            detected
                .iter()
                .all(|d| d.package_manager == PackageManager::Pip)
        );
    }

    #[test]
    fn unreadable_pyproject_is_reported_alongside_readable_manifests() {
        let dir = TempDir::new().unwrap();
        let pyproject = dir.path().join("pyproject.toml");
        let requirements = dir.path().join("requirements.txt");
        fs::write(&pyproject, [0xff]).unwrap();
        fs::write(&requirements, "requests==2.28.0\n").unwrap();

        let detector = ProjectDetector::new(dir.path().to_path_buf());
        let (files, error) = detector.detect_with_diagnostics();

        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, requirements);
        let error = error.unwrap();
        assert_eq!(
            error.to_string(),
            format!("could not read {}", pyproject.display())
        );
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::InvalidData
        );
        assert!(detector.detect().is_err());
    }

    #[test]
    fn test_detect_poetry() {
        let temp_dir = TempDir::new().unwrap();
        let pyproject_path = temp_dir.path().join("pyproject.toml");
        let poetry_lock_path = temp_dir.path().join("poetry.lock");

        fs::write(&pyproject_path, "[tool.poetry]\nname = \"test\"\n").unwrap();
        fs::write(&poetry_lock_path, "").unwrap();

        let detector = ProjectDetector::new(temp_dir.path().to_path_buf());
        let detected = detector.detect().unwrap();

        assert_eq!(detected.len(), 1);
        assert_eq!(detected[0].package_manager, PackageManager::Poetry);
        assert_eq!(detected[0].path, pyproject_path);
    }

    #[test]
    fn test_detect_poetry_without_lock() {
        let temp_dir = TempDir::new().unwrap();
        let pyproject_path = temp_dir.path().join("pyproject.toml");

        fs::write(&pyproject_path, "[tool.poetry]\nname = \"test\"\n").unwrap();

        let detector = ProjectDetector::new(temp_dir.path().to_path_buf());
        let detected = detector.detect().unwrap();

        assert_eq!(detected.len(), 1);
        assert_eq!(detected[0].package_manager, PackageManager::Poetry);
    }

    #[test]
    fn test_detect_pdm() {
        let temp_dir = TempDir::new().unwrap();
        let pyproject_path = temp_dir.path().join("pyproject.toml");
        let pdm_lock_path = temp_dir.path().join("pdm.lock");

        fs::write(&pyproject_path, "[tool.pdm]\n").unwrap();
        fs::write(&pdm_lock_path, "").unwrap();

        let detector = ProjectDetector::new(temp_dir.path().to_path_buf());
        let detected = detector.detect().unwrap();

        assert_eq!(detected.len(), 1);
        assert_eq!(detected[0].package_manager, PackageManager::Pdm);
    }

    #[test]
    fn test_detect_uv() {
        let temp_dir = TempDir::new().unwrap();
        let pyproject_path = temp_dir.path().join("pyproject.toml");
        let uv_lock_path = temp_dir.path().join("uv.lock");

        fs::write(
            &pyproject_path,
            "[project]\nname = \"test\"\ndependencies = []\n",
        )
        .unwrap();
        fs::write(&uv_lock_path, "").unwrap();

        let detector = ProjectDetector::new(temp_dir.path().to_path_buf());
        let detected = detector.detect().unwrap();

        assert_eq!(detected.len(), 1);
        assert_eq!(detected[0].package_manager, PackageManager::Uv);
    }

    #[test]
    fn test_detect_uv_without_lock() {
        let temp_dir = TempDir::new().unwrap();
        let pyproject_path = temp_dir.path().join("pyproject.toml");

        fs::write(
            &pyproject_path,
            "[project]\nname = \"test\"\ndependencies = [\"requests\"]\n",
        )
        .unwrap();

        let detector = ProjectDetector::new(temp_dir.path().to_path_buf());
        let detected = detector.detect().unwrap();

        assert_eq!(detected.len(), 1);
        assert_eq!(detected[0].package_manager, PackageManager::Uv);
    }

    #[test]
    fn test_detect_conda_yml() {
        let temp_dir = TempDir::new().unwrap();
        let env_path = temp_dir.path().join("environment.yml");

        fs::write(&env_path, "name: test\n").unwrap();

        let detector = ProjectDetector::new(temp_dir.path().to_path_buf());
        let detected = detector.detect().unwrap();

        assert_eq!(detected.len(), 1);
        assert_eq!(detected[0].package_manager, PackageManager::Conda);
        assert_eq!(detected[0].path, env_path);
    }

    #[test]
    fn test_detect_conda_yaml() {
        let temp_dir = TempDir::new().unwrap();
        let env_path = temp_dir.path().join("environment.yaml");

        fs::write(&env_path, "name: test\n").unwrap();

        let detector = ProjectDetector::new(temp_dir.path().to_path_buf());
        let detected = detector.detect().unwrap();

        assert_eq!(detected.len(), 1);
        assert_eq!(detected[0].package_manager, PackageManager::Conda);
    }

    #[test]
    fn test_detect_mixed_project() {
        let temp_dir = TempDir::new().unwrap();
        let req_path = temp_dir.path().join("requirements.txt");
        let env_path = temp_dir.path().join("environment.yml");

        fs::write(&req_path, "requests==2.28.0\n").unwrap();
        fs::write(&env_path, "name: test\n").unwrap();

        let detector = ProjectDetector::new(temp_dir.path().to_path_buf());
        let detected = detector.detect().unwrap();

        assert_eq!(detected.len(), 2);
        assert!(
            detected
                .iter()
                .any(|d| d.package_manager == PackageManager::Pip)
        );
        assert!(
            detected
                .iter()
                .any(|d| d.package_manager == PackageManager::Conda)
        );
    }

    #[test]
    fn test_priority_poetry_over_others() {
        let temp_dir = TempDir::new().unwrap();
        let pyproject_path = temp_dir.path().join("pyproject.toml");
        let poetry_lock_path = temp_dir.path().join("poetry.lock");
        let uv_lock_path = temp_dir.path().join("uv.lock");

        fs::write(&pyproject_path, "[tool.poetry]\nname = \"test\"\n").unwrap();
        fs::write(&poetry_lock_path, "").unwrap();
        fs::write(&uv_lock_path, "").unwrap();

        let detector = ProjectDetector::new(temp_dir.path().to_path_buf());
        let detected = detector.detect().unwrap();

        assert_eq!(detected.len(), 1);
        assert_eq!(detected[0].package_manager, PackageManager::Poetry);
        assert!(matches!(
            &detected[0].baseline,
            ManifestBaseline::Locked(path) if path == &poetry_lock_path
        ));

        fs::remove_file(&poetry_lock_path).unwrap();
        let detected = detector.detect().unwrap();
        assert_eq!(detected[0].package_manager, PackageManager::Poetry);
        assert!(matches!(
            &detected[0].baseline,
            ManifestBaseline::Unlocked(Ok(()))
        ));
    }

    #[test]
    fn standalone_pylock_requires_ownership_evidence() {
        let dir = tempfile::tempdir_in(".").unwrap();
        fs::write(
            dir.path().join("pyproject.toml"),
            "[project]\nname = 'test'\n",
        )
        .unwrap();
        fs::write(dir.path().join("pylock.toml"), "").unwrap();

        let detected = ProjectDetector::new(dir.path().to_path_buf())
            .detect()
            .unwrap();
        assert!(matches!(
            &detected[0].baseline,
            ManifestBaseline::Unknown(UnknownReason::UnclearOwnership(_))
        ));
    }

    #[test]
    fn test_pyproject_without_recognizable_manager_is_still_detected() {
        // A dependency-groups-only file has no [project] and no tool
        // table. It must still reach the parser.
        let temp_dir = TempDir::new().unwrap();
        let pyproject_path = temp_dir.path().join("pyproject.toml");
        fs::write(&pyproject_path, "[dependency-groups]\ndev = [\"pytest\"]\n").unwrap();

        let detector = ProjectDetector::new(temp_dir.path().to_path_buf());
        let detected = detector.detect().unwrap();

        assert_eq!(detected.len(), 1);
        assert_eq!(detected[0].path, pyproject_path);
    }

    #[test]
    fn test_poetry_detected_from_subtable_only() {
        let temp_dir = TempDir::new().unwrap();
        let pyproject_path = temp_dir.path().join("pyproject.toml");
        fs::write(
            &pyproject_path,
            "[tool.poetry.dependencies]\nrequests = \"^2.28\"\n",
        )
        .unwrap();

        assert_eq!(
            classify_pyproject(&pyproject_path).unwrap(),
            PackageManager::Poetry
        );
    }

    #[test]
    fn test_pdm_detected_from_dev_dependencies_only() {
        let temp_dir = TempDir::new().unwrap();
        let pyproject_path = temp_dir.path().join("pyproject.toml");
        fs::write(
            &pyproject_path,
            "[tool.pdm.dev-dependencies]\ntest = [\"pytest\"]\n",
        )
        .unwrap();

        assert_eq!(
            classify_pyproject(&pyproject_path).unwrap(),
            PackageManager::Pdm
        );
    }

    #[test]
    fn test_poetry_mention_in_comment_is_not_poetry() {
        let temp_dir = TempDir::new().unwrap();
        let pyproject_path = temp_dir.path().join("pyproject.toml");
        fs::write(
            &pyproject_path,
            "# migrated away from [tool.poetry]\n[project]\nname = \"x\"\ndependencies = []\n",
        )
        .unwrap();

        assert_eq!(
            classify_pyproject(&pyproject_path).unwrap(),
            PackageManager::Uv
        );
    }

    #[test]
    fn test_requirements_order_is_deterministic() {
        let temp_dir = TempDir::new().unwrap();
        for name in [
            "requirements-dev.txt",
            "requirements.txt",
            "requirements-a.txt",
        ] {
            fs::write(temp_dir.path().join(name), "requests\n").unwrap();
        }

        let detector = ProjectDetector::new(temp_dir.path().to_path_buf());
        let names: Vec<String> = detector
            .detect()
            .unwrap()
            .iter()
            .map(|d| d.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();

        assert_eq!(
            names,
            vec![
                "requirements-a.txt".to_string(),
                "requirements-dev.txt".to_string(),
                "requirements.txt".to_string(),
            ]
        );
    }

    #[test]
    fn test_directory_named_like_requirements_is_ignored() {
        let temp_dir = TempDir::new().unwrap();
        fs::create_dir(temp_dir.path().join("requirements-x.txt")).unwrap();

        let detector = ProjectDetector::new(temp_dir.path().to_path_buf());
        assert!(detector.detect().unwrap().is_empty());
    }

    #[test]
    fn test_tool_table_beats_stale_lock_file() {
        let temp_dir = TempDir::new().unwrap();
        let pyproject_path = temp_dir.path().join("pyproject.toml");
        fs::write(&pyproject_path, "[tool.uv]\n[project]\nname = \"x\"\n").unwrap();
        fs::write(temp_dir.path().join("poetry.lock"), "").unwrap();

        assert_eq!(
            classify_pyproject(&pyproject_path).unwrap(),
            PackageManager::Uv
        );
    }

    /// A uv workspace root with `members` globs, and a member directory.
    fn workspace(root_extra: &str, member: &str) -> (TempDir, PathBuf) {
        let temp_dir = TempDir::new().unwrap();
        fs::write(
            temp_dir.path().join("pyproject.toml"),
            format!("[tool.uv.workspace]\nmembers = [\"packages/*\"]\n{root_extra}"),
        )
        .unwrap();
        let member_dir = temp_dir.path().join(member);
        fs::create_dir_all(&member_dir).unwrap();
        fs::write(
            member_dir.join("pyproject.toml"),
            "[project]\nname = \"member\"\ndependencies = [\"requests>=2\"]\n",
        )
        .unwrap();
        (temp_dir, member_dir)
    }

    fn baseline(dir: &Path) -> ManifestBaseline {
        let files = ProjectDetector::new(dir.to_path_buf()).detect().unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].package_manager, PackageManager::Uv);
        files[0].baseline.clone()
    }

    #[test]
    fn a_workspace_member_uses_the_root_lock_over_its_own() {
        let (temp_dir, member) = workspace("", "packages/member");
        fs::write(temp_dir.path().join("uv.lock"), "").unwrap();
        fs::write(member.join("poetry.lock"), "").unwrap();
        let ManifestBaseline::Locked(lock) = baseline(&member) else {
            panic!("expected the workspace lock");
        };
        assert_eq!(
            lock,
            temp_dir.path().canonicalize().unwrap().join("uv.lock")
        );
    }

    #[test]
    fn a_relative_member_path_still_finds_its_workspace() {
        let (temp_dir, member) = workspace("", "packages/member");
        fs::write(temp_dir.path().join("uv.lock"), "").unwrap();
        let cwd = std::env::current_dir().unwrap();
        let relative = pathdiff(&member, &cwd);
        let ManifestBaseline::Locked(lock) = baseline(&relative) else {
            panic!("expected the workspace lock");
        };
        assert_eq!(
            lock,
            temp_dir.path().canonicalize().unwrap().join("uv.lock")
        );
    }

    #[test]
    fn member_globs_are_normalized_and_validated() {
        for members in ["./packages/*", "packages/../packages/*"] {
            let temp_dir = TempDir::new().unwrap();
            fs::write(
                temp_dir.path().join("pyproject.toml"),
                format!("[tool.uv.workspace]\nmembers = [\"{members}\"]\n"),
            )
            .unwrap();
            fs::write(temp_dir.path().join("uv.lock"), "").unwrap();
            let member = temp_dir.path().join("packages/member");
            fs::create_dir_all(&member).unwrap();
            fs::write(member.join("pyproject.toml"), "[project]\nname = \"m\"\n").unwrap();
            assert!(
                matches!(baseline(&member), ManifestBaseline::Locked(_)),
                "{members}"
            );
        }

        let (temp_dir, member) = workspace("", "packages/member");
        fs::write(
            temp_dir.path().join("pyproject.toml"),
            "[tool.uv.workspace]\nmembers = \"packages/*\"\n",
        )
        .unwrap();
        assert!(matches!(
            baseline(&member),
            ManifestBaseline::Unknown(UnknownReason::UnclearOwnership(_))
        ));
    }

    /// `to` expressed relative to `from`, through `..` components.
    fn pathdiff(to: &Path, from: &Path) -> PathBuf {
        let to = to.canonicalize().unwrap();
        let from = from.canonicalize().unwrap();
        let common = to
            .components()
            .zip(from.components())
            .take_while(|(a, b)| a == b)
            .count();
        let mut path = PathBuf::new();
        for _ in from.components().skip(common) {
            path.push("..");
        }
        for component in to.components().skip(common) {
            path.push(component);
        }
        path
    }

    #[test]
    fn excluded_and_unmatched_directories_are_not_members() {
        let (temp_dir, excluded) = workspace("exclude = [\"packages/skip\"]\n", "packages/skip");
        fs::write(temp_dir.path().join("uv.lock"), "").unwrap();
        assert!(matches!(baseline(&excluded), ManifestBaseline::Unlocked(_)));

        // Members match with literal separators: `packages/*` is one level.
        let nested = temp_dir.path().join("packages/a/b");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("pyproject.toml"), "[project]\nname = \"b\"\n").unwrap();
        assert!(matches!(baseline(&nested), ManifestBaseline::Unlocked(_)));
    }

    #[test]
    fn the_nearest_ancestor_manifest_ends_the_search() {
        let temp_dir = TempDir::new().unwrap();
        fs::write(
            temp_dir.path().join("pyproject.toml"),
            "[tool.uv.workspace]\nmembers = [\"inner/*\"]\n",
        )
        .unwrap();
        fs::write(temp_dir.path().join("uv.lock"), "").unwrap();
        let inner = temp_dir.path().join("inner");
        fs::create_dir_all(inner.join("demo")).unwrap();
        fs::write(
            inner.join("pyproject.toml"),
            "[project]\nname = \"inner\"\n",
        )
        .unwrap();
        fs::write(
            inner.join("demo/pyproject.toml"),
            "[project]\nname = \"demo\"\n",
        )
        .unwrap();
        assert!(matches!(
            baseline(&inner.join("demo")),
            ManifestBaseline::Unlocked(_)
        ));

        // A manifest with neither a project nor a workspace still ends it.
        fs::write(inner.join("pyproject.toml"), "[tool.ruff]\n").unwrap();
        assert!(matches!(
            baseline(&inner.join("demo")),
            ManifestBaseline::Unlocked(_)
        ));

        fs::write(inner.join("pyproject.toml"), "[project\n").unwrap();
        assert!(matches!(
            baseline(&inner.join("demo")),
            ManifestBaseline::Unknown(UnknownReason::UnclearOwnership(_))
        ));
    }

    #[test]
    fn members_that_opt_out_keep_their_own_resolution() {
        let (temp_dir, member) = workspace("", "packages/member");
        fs::write(temp_dir.path().join("uv.lock"), "").unwrap();
        fs::write(
            member.join("pyproject.toml"),
            "[project]\nname = \"member\"\n[tool.uv]\nmanaged = false\n",
        )
        .unwrap();
        assert!(matches!(baseline(&member), ManifestBaseline::Unlocked(_)));

        fs::write(
            member.join("pyproject.toml"),
            "[tool.poetry.dependencies]\nrequests = \"^2\"\n",
        )
        .unwrap();
        let files = ProjectDetector::new(member.clone()).detect().unwrap();
        assert_eq!(files[0].package_manager, PackageManager::Poetry);
    }

    #[test]
    fn unlocked_members_read_redirection_at_its_scope() {
        // Overrides are read only from the root, so a member's own are inert.
        let (_temp_dir, member) = workspace("", "packages/member");
        fs::write(
            member.join("pyproject.toml"),
            "[project]\nname = \"member\"\n[tool.uv]\noverride-dependencies = [\"x==1\"]\n",
        )
        .unwrap();
        assert!(matches!(
            baseline(&member),
            ManifestBaseline::Unlocked(Ok(()))
        ));

        let (_temp_dir, member) = workspace(
            "[tool.uv]\noverride-dependencies = [\"requests==2.0\"]\n",
            "packages/member",
        );
        assert!(matches!(
            baseline(&member),
            ManifestBaseline::Unlocked(Err(UnknownReason::Redirected(_)))
        ));

        let (_temp_dir, member) = workspace("", "packages/member");
        fs::write(
            member.join("pyproject.toml"),
            "[project]\nname = \"member\"\n[tool.uv.sources]\nrequests = { path = \"../r\" }\n",
        )
        .unwrap();
        assert!(matches!(
            baseline(&member),
            ManifestBaseline::Unlocked(Err(UnknownReason::Redirected(_)))
        ));
    }
}
