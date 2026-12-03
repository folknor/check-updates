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
            Ok(Some((pm, lock))) => detected_files.push(self.manifest(pyproject_path, pm, lock)),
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
        Self::lock_at(dir, filenames)
            .or_else(|| Self::locate_below(dir, filenames, MAX_SEARCH_DEPTH))
    }

    fn lock_at(dir: &Path, filenames: &[&str]) -> Option<PathBuf> {
        filenames
            .iter()
            .map(|name| dir.join(name))
            .find(|path| path.is_file())
    }

    /// Prefer the nearest eligible directory, then directory name and file order.
    fn locate_below(dir: &Path, filenames: &[&str], depth: usize) -> Option<PathBuf> {
        if depth == 0 {
            return None;
        }
        let mut subdirs = Vec::new();
        let entries = fs::read_dir(dir).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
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
            if let Some(path) = Self::lock_at(subdir, filenames) {
                return Some(path);
            }
        }
        for subdir in &subdirs {
            if let Some(found) = Self::locate_below(subdir, filenames, depth - 1) {
                return Some(found);
            }
        }
        None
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

fn pyproject_context(pyproject_path: &Path) -> anyhow::Result<(PackageManager, Option<PathBuf>)> {
    let contents = fs::read_to_string(pyproject_path)?;
    let dir = pyproject_path.parent().unwrap_or(Path::new("."));

    // Note: `contents.parse::<toml::Value>()` is NOT the same thing as parsing a
    // document - toml 1.x implements `FromStr for Value` in terms of the *value*
    // deserializer, so a whole manifest parses as a bare value (and
    // `[tool.poetry]` comes back as an array). Deserialize a `toml::Table`.
    let tool_table = toml::from_str::<toml::Table>(&contents)
        .ok()
        .and_then(|doc| doc.get("tool").and_then(toml::Value::as_table).cloned());

    let managers = [
        ("poetry", PackageManager::Poetry),
        ("pdm", PackageManager::Pdm),
        ("uv", PackageManager::Uv),
    ];

    for (tool, manager) in &managers {
        if tool_table
            .as_ref()
            .is_some_and(|table| table.contains_key(*tool))
        {
            let lock = ProjectDetector::locate_lock(dir, manager.lock_names());
            return Ok((manager.clone(), lock));
        }
    }

    for (_, manager) in &managers {
        if let Some(lock) = ProjectDetector::lock_at(dir, manager.lock_names()) {
            return Ok((manager.clone(), Some(lock)));
        }
    }

    let names: Vec<_> = managers
        .iter()
        .flat_map(|(_, manager)| manager.lock_names())
        .copied()
        .collect();
    if let Some(lock) = ProjectDetector::locate_below(dir, &names, MAX_SEARCH_DEPTH)
        && let Some((_, manager)) = managers
            .into_iter()
            .find(|(_, manager)| manager.lock_names().iter().any(|name| lock.ends_with(name)))
    {
        return Ok((manager, Some(lock)));
    }

    // Keep the uv sync suggestion for an unmarked pyproject without a manager lock.
    Ok((PackageManager::Uv, None))
}

/// Inspect project-local uv settings that can change the resolution of a
/// plain requirement. The dependency parser only extracts declarations.
pub fn check_unlocked_redirection(project: &Path) -> Result<(), UnknownReason> {
    for filename in ["pyproject.toml", "uv.toml"] {
        let path = project.join(filename);
        let content = match std::fs::read_to_string(&path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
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
        let uv = if filename == "pyproject.toml" {
            config.get("tool").and_then(|tool| tool.get("uv"))
        } else {
            Some(&config)
        };
        for key in [
            "sources",
            "override-dependencies",
            "constraint-dependencies",
        ] {
            if uv.and_then(|uv| uv.get(key)).is_some() {
                return Err(UnknownReason::Redirected(format!(
                    "{} sets {key}, which may change unlocked dependency resolution",
                    path.display()
                )));
            }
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
}
