use crate::launcher::missing_launcher;
use crate::parsers::pep508::{normalize_name, parse};
use crate::parsers::requirements::IndexOptions;
use anyhow::Result;
pub use check_updates_core::global::UpgradeCommand;
use check_updates_core::global::{CommandLine, Verdict};
use check_updates_core::types::Source;
use check_updates_core::{PackageInfo, Version};
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;

/// Source of a globally installed package
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum Origin {
    Uv,
    Pipx { environment: String },
    PipUser { python_version: String },
}

impl std::fmt::Display for Origin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Origin::Uv => write!(f, "uv"),
            Origin::Pipx { .. } => write!(f, "pipx"),
            Origin::PipUser { .. } => write!(f, "pip"),
        }
    }
}

/// A globally installed package
#[derive(Debug, Clone, Serialize)]
pub struct GlobalPackage {
    pub name: String,
    pub installed_version: Option<Version>,
    #[serde(flatten)]
    pub origin: Origin,
    #[serde(skip)]
    source: Source,
}

impl GlobalPackage {
    pub fn should_query_pypi(&self) -> bool {
        self.source == Source::PyPi && self.installed_version.is_some()
    }

    pub fn registry_verdict(&self, info: Option<&PackageInfo>, same_major: bool) -> Verdict {
        let reason = match self.source {
            Source::PyPi => {
                return Verdict::registry(self.installed_version.as_ref(), info, same_major);
            }
            Source::Direct => "installed from a direct reference",
            Source::AlternateRegistry => "installed using an alternate Python index",
            _ => "recorded install options leave the package index uncertain",
        };
        Verdict::NotChecked { reason }
    }
}

pub type GlobalCheck = check_updates_core::global::GlobalCheck<GlobalPackage>;

/// What a single discovery source produced
///
/// `Absent` is the one outcome that is not a problem: the tool is simply not
/// installed on this machine. Every other failure is an error, because a broken
/// or hung `uv` must not look identical to a clean machine.
enum SourceOutcome {
    Found(Vec<GlobalPackage>),
    Absent,
    Failed(String),
}

/// Everything discovery learned, including what it could not learn
#[derive(Debug, Default)]
pub struct DiscoveryOutcome {
    pub packages: Vec<GlobalPackage>,
    /// Human-readable discovery failures and diagnostics, surfaced in the
    /// `--json` `errors` array and printed on the human path.
    pub errors: Vec<String>,
}

/// Describe a failed `Command::output()` spawn, separating "not installed"
/// from "installed but unusable".
fn classify_spawn_error(program: &str, tool: &str, err: &std::io::Error) -> SourceOutcome {
    if missing_launcher(program, err) {
        SourceOutcome::Absent
    } else {
        SourceOutcome::Failed(format!("{tool}: could not run ({err})"))
    }
}

/// Describe a non-zero exit, including whatever the tool said on stderr.
fn failed_exit(output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stderr.trim();
    let detail = if detail.is_empty() {
        "no stderr output".to_string()
    } else {
        detail.lines().take(3).collect::<Vec<_>>().join("; ")
    };
    format!("exited with {} ({detail})", output.status)
}

fn report_uv_tool_list_stderr(stderr: &[u8], errors: &mut Vec<String>) {
    for line in String::from_utf8_lossy(stderr).lines().map(str::trim) {
        if !line.is_empty() && line != "No tools installed" {
            errors.push(format!("uv tool list: {line}"));
        }
    }
}

/// Discovers globally installed packages from various sources
pub struct GlobalPackageDiscovery {}

impl GlobalPackageDiscovery {
    /// `include_prerelease` is accepted and deliberately unused.
    ///
    /// Discovery reports what is installed; an installed pre-release is an
    /// installed package either way, so there is nothing here for the flag to
    /// filter. `--pre-release` acts where the question is "what could this move
    /// to" - the PyPI client, which global mode constructs with the same flag,
    /// and the uv Python catalog, which global and project mode query with it.
    /// It used to be stored in an `_include_prerelease` field that nothing ever
    /// read, which looked like an unimplemented filter rather than an absent
    /// one. The parameter stays so the call site keeps reading as "this flag was
    /// considered here".
    pub fn new(include_prerelease: bool) -> Self {
        let _ = include_prerelease;
        Self {}
    }

    /// Discover all globally installed packages
    ///
    /// A source can contribute packages and diagnostics. A source that is not
    /// installed contributes neither.
    pub fn discover(&self) -> DiscoveryOutcome {
        let mut outcome = DiscoveryOutcome::default();
        let uv = self.discover_uv_tools(&mut outcome.errors);

        let mut absorb = |source: SourceOutcome| match source {
            SourceOutcome::Found(packages) => outcome.packages.extend(packages),
            SourceOutcome::Absent => {}
            SourceOutcome::Failed(message) => outcome.errors.push(message),
        };

        absorb(uv);
        for source in self.discover_pipx_packages() {
            absorb(source);
        }
        absorb(match self.discover_pip_user_packages() {
            Ok(packages) => SourceOutcome::Found(packages),
            Err(e) => SourceOutcome::Failed(format!("pip --user: {e}")),
        });

        outcome
    }

    /// Discover uv tools using `uv tool list`
    fn discover_uv_tools(&self, errors: &mut Vec<String>) -> SourceOutcome {
        match Command::new("uv").args(["tool", "list"]).output() {
            Ok(output) if output.status.success() => {
                // uv can skip broken tools and still exit successfully. Keep its
                // diagnostics alongside any tools listed on stdout.
                report_uv_tool_list_stderr(&output.stderr, errors);
                match self.parse_uv_tool_list(&String::from_utf8_lossy(&output.stdout)) {
                    Ok(mut packages) => {
                        if !packages.is_empty() {
                            match uv_tool_dir() {
                                Ok(root) => {
                                    for package in &mut packages {
                                        package.source = uv_install_source(&root, &package.name);
                                    }
                                }
                                Err(error) => errors.push(format!("uv tool dir: {error}")),
                            }
                        }
                        SourceOutcome::Found(packages)
                    }
                    Err(e) => SourceOutcome::Failed(format!("uv tool list: unparseable ({e})")),
                }
            }
            Ok(output) => SourceOutcome::Failed(format!("uv tool list: {}", failed_exit(&output))),
            Err(e) => classify_spawn_error("uv", "uv tool list", &e),
        }
    }

    /// Parse output of `uv tool list`
    /// Format: "package_name vX.Y.Z" or "package_name X.Y.Z"
    /// May also have lines starting with "-" for entry points (skip these)
    fn parse_uv_tool_list(&self, output: &str) -> Result<Vec<GlobalPackage>> {
        let mut packages = Vec::new();
        if output.trim() == "No tools installed" {
            return Ok(packages);
        }

        for (index, line) in output.lines().enumerate() {
            let line = line.trim_end();
            if line.trim().is_empty() || line.trim_start().starts_with("- ") {
                continue;
            }

            let mut columns = line.split_whitespace();
            let (Some(name), Some(version)) = (columns.next(), columns.next()) else {
                anyhow::bail!("expected a tool name and version on line {}", index + 1);
            };
            if line.starts_with(char::is_whitespace)
                || columns.next().is_some()
                || !name
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                || !name
                    .as_bytes()
                    .last()
                    .is_some_and(u8::is_ascii_alphanumeric)
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            {
                anyhow::bail!("unexpected tool row on line {}", index + 1);
            }

            packages.push(GlobalPackage {
                name: name.to_string(),
                installed_version: Version::from_str(version.strip_prefix('v').unwrap_or(version))
                    .ok(),
                origin: Origin::Uv,
                // The listing includes direct installs. Keep these rows
                // unchecked until we can locate the receipts.
                source: Source::AmbiguousRegistry,
            });
        }

        Ok(packages)
    }

    /// Discover pipx packages
    ///
    /// Returns one outcome for the `pipx list` probe and, when that probe
    /// failed, a second one for the directory fallback. A failing `pipx` is
    /// reported even if the fallback happens to find venvs, because the two
    /// answers can disagree.
    fn discover_pipx_packages(&self) -> Vec<SourceOutcome> {
        // Try `pipx list --json` for structured output
        let probe = match Command::new("pipx").args(["list", "--json"]).output() {
            Ok(output) if output.status.success() => {
                match self.parse_pipx_json(&String::from_utf8_lossy(&output.stdout)) {
                    Ok(packages) => return vec![SourceOutcome::Found(packages)],
                    Err(e) => SourceOutcome::Failed(format!("pipx list --json: unparseable ({e})")),
                }
            }
            Ok(output) => {
                SourceOutcome::Failed(format!("pipx list --json: {}", failed_exit(&output)))
            }
            Err(e) => classify_spawn_error("pipx", "pipx list --json", &e),
        };

        let fallback = match self.discover_pipx_from_directory() {
            Ok(packages) => SourceOutcome::Found(packages),
            Err(e) => SourceOutcome::Failed(format!("pipx venv scan: {e}")),
        };

        vec![probe, fallback]
    }

    /// Parse pipx list --json output
    fn parse_pipx_json(&self, json_str: &str) -> Result<Vec<GlobalPackage>> {
        let data: serde_json::Value = serde_json::from_str(json_str)?;
        let venvs = data
            .get("venvs")
            .and_then(serde_json::Value::as_object)
            .ok_or_else(|| anyhow::anyhow!("missing venvs object"))?;
        // The venv key gives us an identity even when the version metadata is unreadable.
        Ok(venvs
            .iter()
            .map(|(environment, venv)| {
                let main_package = &venv["metadata"]["main_package"];
                GlobalPackage {
                    name: pipx_distribution(main_package)
                        .unwrap_or(environment)
                        .to_string(),
                    installed_version: pipx_recorded_version(main_package),
                    source: pipx_install_source(main_package),
                    origin: Origin::Pipx {
                        environment: environment.clone(),
                    },
                }
            })
            .collect())
    }

    fn discover_pipx_from_directory(&self) -> Result<Vec<GlobalPackage>> {
        let pipx_home = std::env::var_os("PIPX_HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from)
            .map(|path| {
                if let Ok(relative) = path.strip_prefix("~")
                    && let Some(home) = dirs::home_dir()
                {
                    return home.join(relative);
                }
                path
            })
            // pipx retains an existing legacy home before using the data directory.
            .or_else(|| {
                let home = dirs::home_dir()?;
                [home.join(".local/pipx"), home.join("pipx")]
                    .into_iter()
                    .take(if cfg!(windows) { 2 } else { 1 })
                    .find(|path| path.exists())
            })
            .or_else(|| {
                if cfg!(windows) {
                    dirs::data_local_dir().map(|data| data.join("pipx/pipx"))
                } else {
                    dirs::data_dir().map(|data| data.join("pipx"))
                }
            });
        let Some(pipx_home) = pipx_home else {
            return Ok(Vec::new());
        };

        self.scan_pipx_venvs(&pipx_home.join("venvs"))
    }

    fn scan_pipx_venvs(&self, venvs: &Path) -> Result<Vec<GlobalPackage>> {
        let entries = match fs::read_dir(venvs) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut packages = Vec::new();

        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let environment = entry.file_name().to_string_lossy().into_owned();
            let metadata: serde_json::Value = fs::read(path.join("pipx_metadata.json"))
                .ok()
                .and_then(|data| serde_json::from_slice(&data).ok())
                .unwrap_or_default();
            let main_package = &metadata["main_package"];
            let distribution = pipx_distribution(main_package);
            let name = distribution.unwrap_or(&environment);
            let installed = self
                .get_pipx_package_version(&path, name)
                .or_else(|| distribution.map(|_| pipx_recorded_version(main_package)));
            if let Some(installed_version) = installed {
                packages.push(GlobalPackage {
                    name: name.to_string(),
                    installed_version,
                    origin: Origin::Pipx { environment },
                    source: pipx_install_source(main_package),
                });
            }
        }

        Ok(packages)
    }

    /// Outer None means there was no matching installation metadata.
    fn get_pipx_package_version(
        &self,
        venv_path: &Path,
        package_name: &str,
    ) -> Option<Option<Version>> {
        // Look in the venv's site-packages for the dist-info
        let site_packages = venv_path.join("lib");

        if !site_packages.exists() {
            return None;
        }

        // Find the python directory (e.g., python3.11)
        let python_dir = fs::read_dir(&site_packages)
            .ok()?
            .filter_map(std::result::Result::ok)
            .find(|e| e.file_name().to_string_lossy().starts_with("python"))?;

        let actual_site_packages = python_dir.path().join("site-packages");
        if !actual_site_packages.exists() {
            return None;
        }

        // Look for the dist-info directory
        let normalized_name = normalize_name(package_name);
        for entry in fs::read_dir(&actual_site_packages).ok()? {
            let entry = entry.ok()?;
            if let Some((dist_name, version)) =
                self.parse_dist_info_name(&entry.file_name().to_string_lossy())
                && normalize_name(&dist_name) == normalized_name
            {
                return Some(version);
            }
        }

        None
    }

    /// Discover pip --user packages from ~/.local/lib/python3.x/site-packages/
    /// Now tracks which Python version each package belongs to
    fn discover_pip_user_packages(&self) -> Result<Vec<GlobalPackage>> {
        let user_lib = dirs::home_dir().map(|h| h.join(".local/lib"));

        let Some(user_lib) = user_lib else {
            return Ok(Vec::new());
        };

        self.discover_pip_user_from_directory(&user_lib)
    }

    fn discover_pip_user_from_directory(&self, user_lib: &Path) -> Result<Vec<GlobalPackage>> {
        if !user_lib.exists() {
            return Ok(Vec::new());
        }

        let mut packages = Vec::new();
        let mut python_dirs: Vec<_> = fs::read_dir(user_lib)?
            .filter_map(std::result::Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name();
                let series = name.to_str()?.strip_prefix("python")?;
                if !(series.starts_with("3.") || series.starts_with("2.")) {
                    return None;
                }
                Some((series.to_owned(), entry.path()))
            })
            .collect();

        // Visit newer Python series first.
        python_dirs.sort_by(|(a, _), (b, _)| python_series_key(b).cmp(&python_series_key(a)));

        for (python_version, path) in python_dirs {
            let site_packages = path.join("site-packages");
            if site_packages.exists() {
                packages.extend(self.parse_site_packages(&site_packages, &python_version)?);
            }
        }

        Ok(packages)
    }

    /// Parse a site-packages directory for installed packages
    fn parse_site_packages(
        &self,
        site_packages: &Path,
        python_version: &str,
    ) -> Result<Vec<GlobalPackage>> {
        let mut packages = Vec::new();
        let mut seen = HashSet::new();

        // Look for .dist-info directories
        for entry in fs::read_dir(site_packages)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();

            if let Some((pkg_name, version)) = self.parse_dist_info_name(&name)
                && seen.insert(normalize_name(&pkg_name))
            {
                packages.push(GlobalPackage {
                    // PEP 610 direct_url.json is written for direct references.
                    // An ordinary index install need not record which index supplied it.
                    source: if entry.path().join("direct_url.json").is_file() {
                        Source::Direct
                    } else {
                        Source::PyPi
                    },
                    name: pkg_name,
                    installed_version: version,
                    origin: Origin::PipUser {
                        python_version: python_version.to_string(),
                    },
                });
            }
        }

        Ok(packages)
    }

    /// Parse a dist-info directory name to extract package name and version
    /// Format: "package_name-1.2.3.dist-info"
    fn parse_dist_info_name(&self, name: &str) -> Option<(String, Option<Version>)> {
        let without_suffix = name.strip_suffix(".dist-info")?;

        // Find the last hyphen that separates name from version
        // Version always starts with a digit
        let mut split_idx = None;
        for (i, c) in without_suffix.char_indices().rev() {
            if c == '-' {
                // Check if what follows is a version (starts with digit)
                if without_suffix[i + 1..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_digit())
                {
                    split_idx = Some(i);
                    break;
                }
            }
        }

        // Prefer the legacy split above when a version starts with a digit.
        // For a corrupt version, a normalized dist-info name still has a separator.
        let (pkg_name, version_str) = match split_idx {
            Some(idx) => (&without_suffix[..idx], &without_suffix[idx + 1..]),
            None => without_suffix.rsplit_once('-')?,
        };
        if pkg_name.is_empty() {
            return None;
        }

        let version = Version::from_str(version_str).ok();
        Some((pkg_name.to_string(), version))
    }
}

/// Sort Python series numerically while preserving the original series label.
pub(crate) fn python_series_key(series: &str) -> (Option<(u64, u64)>, &str) {
    let numbers = series
        .split_once('.')
        .and_then(|(major, minor)| Some((major.parse().ok()?, minor.parse().ok()?)));
    (numbers, series)
}

/// Check if a Python version is available on the system
pub fn is_python_available(version: &str) -> bool {
    // Try python3.X --version
    let cmd = format!("python{version}");
    Command::new(&cmd)
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Get the user's home directory path for display
fn get_pip_user_path(python_version: &str) -> String {
    dirs::home_dir()
        .map(|h| h.join(format!(".local/lib/python{python_version}")))
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| format!("~/.local/lib/python{python_version}"))
}

fn uv_tool_dir() -> Result<PathBuf> {
    let output = Command::new("uv").args(["tool", "dir"]).output()?;
    if !output.status.success() {
        anyhow::bail!(failed_exit(&output));
    }
    let listing = std::str::from_utf8(&output.stdout)?.trim_end_matches(['\r', '\n']);
    anyhow::ensure!(!listing.is_empty(), "missing tool directory");
    Ok(PathBuf::from(listing))
}

fn uv_install_source(root: &Path, name: &str) -> Source {
    let name = normalize_name(name);
    // Only inspect the receipt belonging to a valid distribution name.
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Source::PyPi;
    }
    let receipt = fs::read_to_string(root.join(&name).join("uv-receipt.toml"))
        .ok()
        .and_then(|receipt| toml::from_str::<toml::Value>(&receipt).ok());
    let requirement = receipt
        .as_ref()
        .and_then(|receipt| receipt.get("tool")?.get("requirements")?.as_array())
        .and_then(|requirements| {
            requirements.iter().find(|requirement| {
                requirement
                    .get("name")
                    .and_then(toml::Value::as_str)
                    .is_some_and(|recorded_name| normalize_name(recorded_name) == name)
            })
        });

    // A receipt can pin a requirement to an index. When it has no source
    // selector, it does not prove the index used by the historical command.
    match requirement {
        Some(req)
            if ["git", "path", "directory", "editable", "url"]
                .into_iter()
                .any(|key| req.get(key).is_some()) =>
        {
            Source::Direct
        }
        Some(req) if req.get("index").is_some() => Source::AmbiguousRegistry,
        _ => Source::PyPi,
    }
}

fn pipx_install_source(main_package: &serde_json::Value) -> Source {
    if main_package["package_or_url"]
        .as_str()
        .and_then(parse)
        .is_some_and(|requirement| requirement.is_direct_reference())
    {
        return Source::Direct;
    }
    let Some(args) = main_package["pip_args"].as_array() else {
        return Source::PyPi;
    };
    let mut indexes = IndexOptions::default();
    let mut args = args.iter().filter_map(serde_json::Value::as_str).peekable();
    while let Some(arg) = args.next() {
        if let Some((flag, value)) = arg.split_once('=') {
            indexes.observe_flag(flag, value);
        } else if let Some(value) = arg.strip_prefix("-i").filter(|value| !value.is_empty()) {
            indexes.observe_flag("-i", value);
        } else {
            indexes.observe_flag(arg, args.peek().copied().unwrap_or_default());
        }
    }
    indexes.source()
}

fn pipx_distribution(main_package: &serde_json::Value) -> Option<&str> {
    main_package["package"]
        .as_str()
        .filter(|name| !name.is_empty())
}

fn pipx_recorded_version(main_package: &serde_json::Value) -> Option<Version> {
    main_package["package_version"]
        .as_str()
        .and_then(|version| Version::from_str(version).ok())
}

/// Generate upgrade commands for each source
pub fn generate_upgrade_commands(checks: &[GlobalCheck]) -> Vec<UpgradeCommand> {
    upgrade_commands(checks, is_python_available)
}

fn upgrade_commands(
    checks: &[GlobalCheck],
    python_available: impl Fn(&str) -> bool,
) -> Vec<UpgradeCommand> {
    let mut commands = Vec::new();
    let mut by_python: BTreeMap<&str, Vec<String>> = BTreeMap::new();

    for check in checks.iter().filter(|check| check.verdict.can_upgrade()) {
        let Verdict::Outdated { target, .. } = &check.verdict else {
            continue;
        };
        let name = &check.package.name;
        match &check.package.origin {
            Origin::Uv => commands.push(UpgradeCommand::Command(CommandLine::new(
                "uv",
                ["tool", "install", "--", &format!("{name}=={target}")],
            ))),
            // The directory fallback can find environments even when pipx
            // cannot run, so give manual advice for the specific environment.
            Origin::Pipx { environment } => commands.push(UpgradeCommand::Comment(format!(
                "For pipx environment {environment}, reinstall its package at {target} using the original install options."
            ))),
            Origin::PipUser { python_version } => by_python
                .entry(python_version)
                .or_default()
                .push(format!("{name}=={target}")),
        }
    }

    for (py_version, requirements) in by_python {
        if python_available(py_version) {
            let args = ["-m", "pip", "install", "--user", "--upgrade", "--"]
                .into_iter()
                .map(String::from)
                .chain(requirements);
            commands.push(UpgradeCommand::Command(CommandLine::new(
                format!("python{py_version}"),
                args,
            )));
        } else {
            let path = get_pip_user_path(py_version);
            commands.push(UpgradeCommand::Comment(format!(
                "Python {py_version} is no longer installed. Consider removing {path} if nothing uses it."
            )));
        }
    }

    commands
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn not_found_with_a_launcher_reports_a_spawn_failure() {
        let root = tempfile::tempdir_in(".").unwrap();
        let launcher = root.path().join("pipx");
        let error = std::io::Error::from(std::io::ErrorKind::NotFound);
        let program = launcher.to_str().unwrap();
        assert!(matches!(
            classify_spawn_error(program, "pipx list --json", &error),
            SourceOutcome::Absent
        ));
        fs::write(&launcher, "#!/nonexistent/python\n").unwrap();
        assert!(matches!(
            classify_spawn_error(program, "pipx list --json", &error),
            SourceOutcome::Failed(_)
        ));
    }

    #[test]
    fn uv_receipt_identifies_only_direct_requirements_for_the_tool() {
        let root = tempfile::tempdir_in(".").unwrap();
        let tool = root.path().join("some-tool");
        fs::create_dir(&tool).unwrap();
        let receipt = tool.join("uv-receipt.toml");
        for (requirements, direct) in [
            (
                r#"{ name = "some-tool", git = "https://example.invalid/tool.git" }"#,
                true,
            ),
            (r#"{ name = "some-tool", path = "/src/tool.whl" }"#, true),
            (r#"{ name = "some-tool", directory = "/src/tool" }"#, true),
            (r#"{ name = "some-tool", editable = "/src/tool" }"#, true),
            (
                r#"{ name = "some-tool" }, { name = "helper", directory = "/src/helper" }"#,
                false,
            ),
        ] {
            fs::write(
                &receipt,
                format!("[tool]\nrequirements = [{requirements}]\n"),
            )
            .unwrap();
            assert_eq!(
                uv_install_source(root.path(), "some-tool") == Source::Direct,
                direct
            );
        }
    }

    #[test]
    fn pip_user_direct_url_metadata_preserves_version_but_skips_pypi() {
        let discovery = GlobalPackageDiscovery::new(false);
        let site_packages = tempfile::tempdir_in(".").unwrap();
        let dist_info = site_packages.path().join("example-1.0.dist-info");
        fs::create_dir(&dist_info).unwrap();
        fs::write(
            dist_info.join("direct_url.json"),
            r#"{"url":"https://example.invalid/example.git","vcs_info":{"vcs":"git","commit_id":"abc"}}"#,
        )
        .unwrap();
        let packages = discovery
            .parse_site_packages(site_packages.path(), "3.12")
            .unwrap();
        let package = &packages[0];
        assert!(package.installed_version.is_some());
        assert!(!package.should_query_pypi());
        assert!(matches!(
            package.registry_verdict(None, false),
            Verdict::NotChecked {
                reason: "installed from a direct reference"
            }
        ));
    }

    #[test]
    fn test_parse_uv_tool_list() {
        let discovery = GlobalPackageDiscovery::new(false);
        let output = r#"ruff v0.14.10
    - ruff
ty v0.0.5
    - ty
"#;
        let packages = discovery.parse_uv_tool_list(output).unwrap();
        assert_eq!(packages.len(), 2);
        assert!(packages.iter().all(|package| !package.should_query_pypi()));
        assert_eq!(packages[0].name, "ruff");
        assert_eq!(
            packages[0].installed_version.as_ref().unwrap().to_string(),
            "0.14.10"
        );
        assert_eq!(packages[0].origin, Origin::Uv);
        assert_eq!(packages[1].name, "ty");
        assert_eq!(
            packages[1].installed_version.as_ref().unwrap().to_string(),
            "0.0.5"
        );
    }

    #[test]
    fn test_parse_uv_tool_list_without_v_prefix() {
        let discovery = GlobalPackageDiscovery::new(false);
        let output = "black 24.10.0\n";
        let packages = discovery.parse_uv_tool_list(output).unwrap();
        assert_eq!(packages.len(), 1);
        assert_eq!(packages[0].name, "black");
        assert_eq!(
            packages[0].installed_version.as_ref().unwrap().to_string(),
            "24.10.0"
        );
    }

    #[test]
    fn uv_tool_listing_distinguishes_unreadable_version_and_changed_format() {
        let discovery = GlobalPackageDiscovery::new(false);
        let packages = discovery
            .parse_uv_tool_list("ruff v?\n    - ruff\n")
            .unwrap();
        assert_eq!(packages[0].name, "ruff");
        assert!(packages[0].installed_version.is_none());
        assert!(
            discovery
                .parse_uv_tool_list("listing format changed")
                .is_err()
        );
        assert!(discovery.parse_uv_tool_list("unexpected").is_err());
        assert!(discovery.parse_uv_tool_list("").unwrap().is_empty());
        assert!(
            discovery
                .parse_uv_tool_list("No tools installed\n")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn uv_tool_list_stderr_reports_diagnostics_and_skips_empty_status() {
        let mut errors = Vec::new();
        report_uv_tool_list_stderr(b"  \nNo tools installed\r\n", &mut errors);
        assert!(errors.is_empty());

        report_uv_tool_list_stderr(
            b"warning: failed to read tool version\n\nwarning: malformed tool receipt\n",
            &mut errors,
        );
        assert_eq!(
            errors,
            [
                "uv tool list: warning: failed to read tool version",
                "uv tool list: warning: malformed tool receipt",
            ]
        );
    }

    #[test]
    fn test_parse_pipx_json() {
        let discovery = GlobalPackageDiscovery::new(false);
        let json = r#"{
            "venvs": {
                "black": {
                    "metadata": {
                        "main_package": {
                            "package": "black",
                            "package_or_url": "https://example.invalid/black.whl",
                            "package_version": "24.10.0"
                        }
                    }
                },
                "ruff-preview": {
                    "metadata": {
                        "main_package": {
                            "package": "ruff",
                            "package_or_url": "ruff==0.14.9",
                            "package_version": "0.14.9"
                        }
                    }
                }
            }
        }"#;
        let packages = discovery.parse_pipx_json(json).unwrap();
        assert_eq!(packages.len(), 2);
        let black = packages.iter().find(|p| p.name == "black").unwrap();
        assert_eq!(
            black.installed_version.as_ref().unwrap().to_string(),
            "24.10.0"
        );
        assert!(!black.should_query_pypi());
        let ruff = packages.iter().find(|p| p.name == "ruff").unwrap();
        assert!(ruff.should_query_pypi());
        assert_eq!(
            ruff.origin,
            Origin::Pipx {
                environment: "ruff-preview".to_string(),
            }
        );
    }

    #[test]
    fn pipx_distinguishes_unreadable_version_and_missing_venvs() {
        let discovery = GlobalPackageDiscovery::new(false);
        let packages = discovery
            .parse_pipx_json(
                r#"{"venvs":{"ruff":{"metadata":{"main_package":{"package_version":"?"}}}}}"#,
            )
            .unwrap();
        assert_eq!(packages[0].name, "ruff");
        assert!(packages[0].installed_version.is_none());
        assert!(discovery.parse_pipx_json("{}").is_err());
    }

    #[test]
    fn test_pipx_fallback_reads_suffixed_environment() {
        let discovery = GlobalPackageDiscovery::new(false);
        let home = tempfile::tempdir_in(".").unwrap();
        let venvs = home.path().join("venvs");
        let venv = venvs.join("ruff-preview");
        fs::create_dir_all(&venv).unwrap();
        fs::write(
            venv.join("pipx_metadata.json"),
            r#"{"main_package":{"package":"ruff","package_or_url":"ruff @ https://example.invalid/ruff.whl","package_version":"0.14.9"}}"#,
        )
        .unwrap();

        let packages = discovery.scan_pipx_venvs(&venvs).unwrap();
        assert_eq!(packages.len(), 1);
        assert_eq!(packages[0].name, "ruff");
        assert_eq!(
            packages[0].installed_version.as_ref().unwrap().to_string(),
            "0.14.9"
        );
        assert!(!packages[0].should_query_pypi());
        assert_eq!(
            packages[0].origin,
            Origin::Pipx {
                environment: "ruff-preview".to_string(),
            }
        );
    }

    #[test]
    fn test_pipx_fallback_matches_normalized_distribution_name() {
        let discovery = GlobalPackageDiscovery::new(false);
        let venv = tempfile::tempdir_in(".").unwrap();
        let site_packages = venv.path().join("lib/python3.12/site-packages");
        fs::create_dir_all(site_packages.join("poetry_core-9.0.0.dist-info")).unwrap();

        assert_eq!(
            discovery.get_pipx_package_version(venv.path(), "poetry"),
            None
        );

        fs::create_dir(site_packages.join("poetry-2.0.0.dist-info")).unwrap();
        fs::create_dir(site_packages.join("zope_interface-7.0.0.dist-info")).unwrap();
        for (name, expected) in [("poetry", "2.0.0"), ("Zope.Interface", "7.0.0")] {
            let version = discovery
                .get_pipx_package_version(venv.path(), name)
                .flatten()
                .unwrap();
            assert_eq!(version.to_string(), expected);
        }
    }

    #[test]
    fn test_pip_user_keeps_packages_from_each_python_series() {
        let discovery = GlobalPackageDiscovery::new(false);
        let user_lib = tempfile::tempdir_in(".").unwrap();
        for (series, version) in [("3.9", "1.0.0"), ("3.12", "2.0.0")] {
            let site_packages = user_lib
                .path()
                .join(format!("python{series}/site-packages"));
            for name in ["zope_interface", "zope.interface"] {
                fs::create_dir_all(site_packages.join(format!("{name}-{version}.dist-info")))
                    .unwrap();
            }
        }

        let packages = discovery
            .discover_pip_user_from_directory(user_lib.path())
            .unwrap();
        assert_eq!(packages.len(), 2);
        for (package, (series, version)) in
            packages.iter().zip([("3.12", "2.0.0"), ("3.9", "1.0.0")])
        {
            assert_eq!(normalize_name(&package.name), "zope-interface");
            assert_eq!(
                package.origin,
                Origin::PipUser {
                    python_version: series.to_string(),
                }
            );
            assert_eq!(
                package.installed_version.as_ref().unwrap().to_string(),
                version
            );
        }
    }

    #[test]
    fn test_parse_dist_info_name() {
        let discovery = GlobalPackageDiscovery::new(false);

        // Simple case
        let result = discovery.parse_dist_info_name("requests-2.28.0.dist-info");
        assert!(result.is_some());
        let (name, version) = result.unwrap();
        assert_eq!(name, "requests");
        assert_eq!(version.unwrap().to_string(), "2.28.0");

        // Package with hyphen in name
        let result = discovery.parse_dist_info_name("typing-extensions-4.12.2.dist-info");
        assert!(result.is_some());
        let (name, version) = result.unwrap();
        assert_eq!(name, "typing-extensions");
        assert_eq!(version.unwrap().to_string(), "4.12.2");

        // Package with underscore
        assert_eq!(
            discovery.parse_dist_info_name("my_package-unknown.dist-info"),
            Some(("my_package".to_string(), None))
        );

        let result = discovery.parse_dist_info_name("my_package-1.0.0.dist-info");
        assert!(result.is_some());
        let (name, version) = result.unwrap();
        assert_eq!(name, "my_package");
        assert_eq!(version.unwrap().to_string(), "1.0.0");
    }

    #[test]
    fn failed_registry_lookups_leave_both_version_fields_and_severity_null() {
        let package = GlobalPackage {
            name: "sample".to_owned(),
            installed_version: Some("1.0".parse().unwrap()),
            origin: Origin::Uv,
            source: Source::PyPi,
        };
        let verdict = package.registry_verdict(None, false);
        let row = serde_json::to_value(GlobalCheck { package, verdict }).unwrap();
        assert_eq!(row["check_failed"], true);
        for key in ["latest", "latest_version", "severity"] {
            assert_eq!(row.get(key), Some(&serde_json::Value::Null));
        }
    }

    #[test]
    fn test_global_source_display() {
        assert_eq!(Origin::Uv.to_string(), "uv");
        assert_eq!(
            Origin::Pipx {
                environment: "ruff-preview".to_string(),
            }
            .to_string(),
            "pipx"
        );
        assert_eq!(
            Origin::PipUser {
                python_version: "3.11".to_string()
            }
            .to_string(),
            "pip"
        );
    }

    fn test_verdict(installed: &str, latest: &str) -> Verdict {
        let installed = installed.parse().unwrap();
        let latest = latest.parse().unwrap();
        Verdict::compare(&installed, &latest, &latest)
    }

    #[test]
    fn test_generate_upgrade_commands() {
        let checks = vec![
            GlobalCheck {
                package: GlobalPackage {
                    source: Source::PyPi,
                    name: "ruff".to_string(),
                    installed_version: Some(Version::from_str("0.14.9").unwrap()),
                    origin: Origin::Uv,
                },
                verdict: test_verdict("0.14.9", "0.14.10"),
            },
            GlobalCheck {
                package: GlobalPackage {
                    source: Source::PyPi,
                    name: "black".to_string(),
                    installed_version: Some(Version::from_str("24.1.0").unwrap()),
                    origin: Origin::Pipx {
                        environment: "black-preview".to_string(),
                    },
                },
                verdict: test_verdict("24.1.0", "24.10.0"),
            },
            GlobalCheck {
                package: GlobalPackage {
                    source: Source::PyPi,
                    name: "requests".to_string(),
                    installed_version: Some(Version::from_str("2.28.0").unwrap()),
                    origin: Origin::PipUser {
                        python_version: "3.11".to_string(),
                    },
                },
                verdict: test_verdict("2.28.0", "2.32.3"),
            },
            GlobalCheck {
                package: GlobalPackage {
                    source: Source::PyPi,
                    name: "flask".to_string(),
                    installed_version: Some(Version::from_str("2.3.3").unwrap()),
                    origin: Origin::PipUser {
                        python_version: "3.11".to_string(),
                    },
                },
                verdict: test_verdict("2.3.3", "3.0.0"),
            },
            GlobalCheck {
                package: GlobalPackage {
                    source: Source::PyPi,
                    name: "unchecked".to_string(),
                    installed_version: None,
                    origin: Origin::Uv,
                },
                verdict: Verdict::unknown("registry lookup failed"),
            },
        ];

        let commands = upgrade_commands(&checks, |version| version == "3.11");
        assert_eq!(commands.len(), 3);
        assert_eq!(
            commands[0].to_string(),
            "uv tool install -- 'ruff==0.14.10'"
        );
        assert!(matches!(
            &commands[1],
            UpgradeCommand::Comment(message) if message.contains("black-preview") && message.contains("24.10.0")
        ));
        assert_eq!(
            commands[2].to_string(),
            "python3.11 -m pip install --user --upgrade -- 'requests==2.32.3' 'flask==3.0.0'"
        );

        let commands = upgrade_commands(&checks, |_| false);
        assert!(matches!(
            &commands[2],
            UpgradeCommand::Comment(message) if message.contains("Python 3.11")
        ));
    }
}
