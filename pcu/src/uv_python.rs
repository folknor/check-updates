use crate::global::missing_launcher;
use anyhow::Result;
use check_updates_core::global::{CommandLine, UpgradeCommand};
use check_updates_core::{DependencyResolver, UpdateSeverity, Version};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;
use std::sync::OnceLock;

/// Why `uv python list` did not produce a usable listing.
///
/// Callers that previously saw an empty vector for every one of these cases now
/// get a distinguishable error, so a broken `uv` no longer looks like a machine
/// with no Pythons. `NotInstalled` is the benign case: rendering it as an error
/// to the user would be noise on a machine that simply does not use uv.
#[derive(Debug, thiserror::Error)]
pub enum UvPythonError {
    #[error("`uv` is not installed or not on PATH")]
    NotInstalled,
    #[error("`uv python list` failed ({status}): {stderr}")]
    CommandFailed { status: String, stderr: String },
    #[error(
        "`uv python list` returned no download-available rows, so the latest available Python per series is unknown (is `--only-installed`, `UV_PYTHON_DOWNLOADS=never` or `--offline` in effect?)"
    )]
    NoDownloadBaseline,
    #[error("`uv python list` reported an unreadable version for {full_name}")]
    UnreadableVersion { full_name: String },
}

/// Cached outcome of a single `uv python list` invocation.
#[derive(Debug, Clone)]
enum UvListOutcome {
    Ok(String),
    NotInstalled,
    Failed { status: String, stderr: String },
}

static UV_PYTHON_LIST: OnceLock<UvListOutcome> = OnceLock::new();

/// Run `uv python list` once per process and hand out the cached outcome.
///
/// The cache stores the *failure* as well as the success, so caching does not
/// turn "uv is broken" into "uv said nothing": every caller sees the same
/// explicit error rather than an empty listing.
fn uv_python_list_outcome() -> &'static UvListOutcome {
    UV_PYTHON_LIST.get_or_init(
        || match Command::new("uv").args(["python", "list"]).output() {
            Ok(o) if o.status.success() => {
                UvListOutcome::Ok(String::from_utf8_lossy(&o.stdout).into_owned())
            }
            Ok(o) => UvListOutcome::Failed {
                status: o
                    .status
                    .code()
                    .map_or_else(|| "signal".to_string(), |c| c.to_string()),
                stderr: String::from_utf8_lossy(&o.stderr).trim().to_string(),
            },
            Err(e) if missing_launcher("uv", &e) => UvListOutcome::NotInstalled,
            Err(e) => UvListOutcome::Failed {
                status: "spawn failed".to_string(),
                stderr: e.to_string(),
            },
        },
    )
}

/// The raw stdout of `uv python list`, or why it is not available.
pub fn uv_python_list() -> std::result::Result<&'static str, UvPythonError> {
    match uv_python_list_outcome() {
        UvListOutcome::Ok(s) => Ok(s.as_str()),
        UvListOutcome::NotInstalled => Err(UvPythonError::NotInstalled),
        UvListOutcome::Failed { status, stderr } => Err(UvPythonError::CommandFailed {
            status: status.clone(),
            stderr: stderr.clone(),
        }),
    }
}

/// Information about an installed uv-managed Python version
#[derive(Debug, Clone, Serialize)]
pub struct UvPythonInfo {
    /// Full implementation name (e.g., "cpython-3.11.5-linux-x86_64-gnu")
    pub full_name: String,
    /// Python version (e.g., "3.11.5")
    pub version: Version,
    /// Installation path (if installed, otherwise None)
    pub path: Option<PathBuf>,
    /// Whether this is installed or just available for download
    pub is_installed: bool,
    /// Whether this interpreter lives in uv's own Python install directory.
    /// A `/usr/bin/python3.12` row is listed by `uv python list` but is a system
    /// interpreter: `uv python install` would add a separate uv copy rather than
    /// upgrade it, so the distinction has to survive into the output.
    pub is_uv_managed: bool,
    /// Python implementation type (cpython, pypy, graalpy, etc.)
    pub implementation: String,
}

// Rows with unrecognised status are excluded before release data is built.
#[derive(Debug)]
pub(crate) enum UvPythonRow {
    Installed(UvPythonInfo),
    Downloadable(Version),
    UnreadableVersion(String),
}

type PythonSeries = (u64, u64);

fn series_of(version: &Version) -> PythonSeries {
    (version.major, version.minor)
}

/// CPython release data from a listing with at least one explicit download row.
pub(crate) struct PythonReleases {
    latest_by_series: HashMap<PythonSeries, Version>,
}

impl PythonReleases {
    pub(crate) fn from_listing(rows: &[UvPythonRow]) -> Result<Self, UvPythonError> {
        let mut has_download = false;
        let mut latest_by_series = HashMap::new();
        for row in rows {
            let version = match row {
                UvPythonRow::Installed(info) => &info.version,
                UvPythonRow::Downloadable(version) => {
                    has_download = true;
                    version
                }
                UvPythonRow::UnreadableVersion(full_name) => {
                    return Err(UvPythonError::UnreadableVersion {
                        full_name: full_name.clone(),
                    });
                }
            };
            let latest = latest_by_series
                .entry(series_of(version))
                .or_insert_with(|| version.clone());
            if version > &*latest {
                *latest = version.clone();
            }
        }
        // A format change that yields no usable download rows is already an error
        // for both the global checks and the Python header.
        if !has_download {
            return Err(UvPythonError::NoDownloadBaseline);
        }
        Ok(Self { latest_by_series })
    }

    pub(crate) fn latest_in_series(&self, version: &Version) -> Option<&Version> {
        self.latest_by_series.get(&series_of(version))
    }

    pub(crate) fn latest_overall(&self) -> Option<&Version> {
        self.latest_by_series.values().max()
    }
}

/// Does this column look like an interpreter path rather than a status marker?
fn is_path_like(s: &str) -> bool {
    s.starts_with('/') || s.starts_with('~') || s.contains(std::path::MAIN_SEPARATOR)
}

/// Root of uv's managed Python installations, if it can be determined.
fn uv_python_install_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("UV_PYTHON_INSTALL_DIR")
        && !dir.is_empty()
    {
        return Some(PathBuf::from(dir));
    }
    dirs::data_dir().map(|d| d.join("uv").join("python"))
}

/// Is this interpreter path inside uv's managed Python directory?
fn path_is_uv_managed(path: &Path) -> bool {
    if let Some(root) = uv_python_install_dir()
        && path.starts_with(&root)
    {
        return true;
    }
    // Fallback for non-default layouts: an adjacent `uv/python` pair anywhere in
    // the path. Cheaper than shelling out to `uv python dir`.
    let comps: Vec<_> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    comps.windows(2).any(|w| w[0] == "uv" && w[1] == "python")
}

/// Result of checking a Python series for updates
#[derive(Debug, Clone, Serialize)]
pub struct UvPythonCheck {
    /// The major.minor series (e.g., "3.11")
    pub series: String,
    /// Currently installed version in this series
    pub installed_version: Version,
    /// Latest available patch in this series from `uv python list`
    pub latest_version: Version,
    /// Whether an update is available
    pub has_update: bool,
    /// Full uv python info for the installed version
    pub python_info: UvPythonInfo,
}

impl UvPythonCheck {
    /// Get update severity for coloring (patch or minor)
    ///
    /// Asks [`DependencyResolver::calculate_severity`] rather than comparing
    /// major and minor by hand: that is the one definition of the
    /// classification, and it agrees with the `Ord` that decided `has_update`.
    /// The hand-rolled version called any equal-major-minor move a patch even
    /// when it was not an update at all, and had no answer for a move that is
    /// newer without changing the triple.
    pub fn is_patch_update(&self) -> bool {
        DependencyResolver::calculate_severity(
            Some(&self.installed_version),
            Some(&self.latest_version),
        ) == Some(UpdateSeverity::Patch)
    }
}

/// Discovery and checking for uv-managed Python installations
pub struct UvPythonDiscovery {}

impl Default for UvPythonDiscovery {
    fn default() -> Self {
        Self::new()
    }
}

impl UvPythonDiscovery {
    pub fn new() -> Self {
        Self {}
    }

    /// Parse recognised CPython rows from `uv python list`.
    pub(crate) fn parse_uv_python_list(&self, output: &str) -> Vec<UvPythonRow> {
        let mut versions = Vec::new();

        for line in output.lines() {
            let Some((full_name, details)) = line.trim().split_once(char::is_whitespace) else {
                continue;
            };

            // Skip other implementations and free-threaded variants.
            let Some(name) = full_name.strip_prefix("cpython-") else {
                continue;
            };
            if name.contains("+freethreaded") {
                continue;
            }
            let downloadable = details.trim() == "<download available>";
            let path = details
                .split_whitespace()
                .next()
                .filter(|p| is_path_like(p));
            if !downloadable && path.is_none() {
                continue;
            }
            let Some(version) = name
                .split('-')
                .next()
                .and_then(|v| Version::from_str(v).ok())
            else {
                versions.push(UvPythonRow::UnreadableVersion(full_name.to_string()));
                continue;
            };

            if downloadable {
                versions.push(UvPythonRow::Downloadable(version));
            } else if let Some(path) = path {
                let path = PathBuf::from(path);
                let is_uv_managed = path_is_uv_managed(&path);
                versions.push(UvPythonRow::Installed(UvPythonInfo {
                    full_name: full_name.to_string(),
                    version,
                    path: Some(path),
                    is_installed: true,
                    is_uv_managed,
                    implementation: "cpython".to_string(),
                }));
            }
        }

        versions
    }

    /// Build the per-series checks from an already parsed listing.
    ///
    /// Split out from [`Self::discover_and_check`] so the whole decision path is
    /// testable from a fixture without running `uv`.
    fn checks_from_versions(
        &self,
        all_versions: Vec<UvPythonRow>,
    ) -> std::result::Result<Vec<UvPythonCheck>, UvPythonError> {
        let releases = PythonReleases::from_listing(&all_versions)?;

        // Pick the newest installed build per series and prefer the uv-managed
        // copy when two builds share a version.
        let mut best_installed: HashMap<PythonSeries, UvPythonInfo> = HashMap::new();
        for row in all_versions {
            let UvPythonRow::Installed(python) = row else {
                continue;
            };
            let series = series_of(&python.version);
            match best_installed.get(&series) {
                Some(existing)
                    if existing.version > python.version
                        || (existing.version == python.version && existing.is_uv_managed) => {}
                _ => {
                    best_installed.insert(series, python);
                }
            }
        }

        let mut checks: Vec<UvPythonCheck> = best_installed
            .into_iter()
            .filter_map(|(series, python)| {
                let latest = releases.latest_in_series(&python.version)?;
                Some(UvPythonCheck {
                    series: format!("{}.{}", series.0, series.1),
                    installed_version: python.version.clone(),
                    latest_version: latest.clone(),
                    has_update: latest > &python.version,
                    python_info: python,
                })
            })
            .collect();

        checks.sort_by(|a, b| a.installed_version.cmp(&b.installed_version));
        Ok(checks)
    }

    /// Discover installed uv Python versions and check for updates
    ///
    /// A missing `uv` contributes no checks. A failed command or a listing
    /// without download rows remains an error.
    pub async fn discover_and_check(&self) -> Result<Vec<UvPythonCheck>> {
        let stdout = match uv_python_list() {
            Ok(stdout) => stdout,
            Err(UvPythonError::NotInstalled) => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let all_versions = self.parse_uv_python_list(stdout);
        Ok(self.checks_from_versions(all_versions)?)
    }
}

/// Generate upgrade commands for outdated uv Python versions
pub fn generate_uv_python_upgrade_commands(checks: &[UvPythonCheck]) -> Vec<UpgradeCommand> {
    let mut commands = Vec::new();

    let outdated: Vec<_> = checks.iter().filter(|c| c.has_update).collect();

    if outdated.is_empty() {
        return commands;
    }

    // Generate: uv python install 3.11.14
    for check in outdated {
        if !check.python_info.is_uv_managed {
            // The outdated interpreter in this series is a system Python that uv
            // merely found on PATH. `uv python install` will not upgrade it - it
            // installs a separate uv-managed copy - so say so instead of letting
            // the command imply an in-place upgrade.
            commands.push(UpgradeCommand::Comment(format!(
                "Python {} in series {} is a system interpreter ({}); the command below installs a separate uv-managed copy",
                check.installed_version,
                check.series,
                check
                    .python_info
                    .path
                    .as_ref()
                    .map_or_else(|| "path unknown".to_string(), |p| p.display().to_string()),
            )));
        }
        commands.push(UpgradeCommand::Command(CommandLine::new(
            "uv",
            ["python", "install", check.latest_version.original.as_str()],
        )));
    }

    commands
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_uv_python_list() {
        let discovery = UvPythonDiscovery::new();
        let output = r#"cpython-3.11.5-linux-x86_64-gnu     /home/user/.local/share/uv/python/cpython-3.11.5-linux-x86_64-gnu/bin/python3.11
cpython-3.12.2-linux-x86_64-gnu     /usr/bin/python3.12
cpython-3.13.0-linux-x86_64-gnu     <download available>
"#;
        let versions = discovery.parse_uv_python_list(output);

        let [
            UvPythonRow::Installed(first),
            UvPythonRow::Installed(second),
            UvPythonRow::Downloadable(download),
        ] = versions.as_slice()
        else {
            panic!("expected two installed rows and one download");
        };
        assert_eq!(first.version.to_string(), "3.11.5");
        assert_eq!(first.implementation, "cpython");
        assert!(first.is_installed);
        assert!(first.path.is_some());
        assert_eq!(second.version.to_string(), "3.12.2");
        assert!(second.is_installed);
        assert!(second.path.is_some());
        assert_eq!(download.to_string(), "3.13.0");
    }

    #[test]
    fn test_parse_uv_python_list_skip_freethreaded() {
        let discovery = UvPythonDiscovery::new();
        let output = r#"cpython-3.13.0+freethreaded-linux-x86_64-gnu     /path/to/python
cpython-3.12.2-linux-x86_64-gnu     /usr/bin/python3.12
"#;
        let versions = discovery.parse_uv_python_list(output);

        // Should only have 1 version (freethreaded skipped)
        assert_eq!(versions.len(), 1);
        let UvPythonRow::Installed(info) = &versions[0] else {
            panic!("expected an installed row");
        };
        assert_eq!(info.version.to_string(), "3.12.2");
    }

    #[test]
    fn test_parse_uv_python_list_skip_non_cpython() {
        let discovery = UvPythonDiscovery::new();
        let output = r#"pypy-3.10.14-linux-x86_64-gnu     /path/to/pypy
cpython-3.12.2-linux-x86_64-gnu     /usr/bin/python3.12
"#;
        let versions = discovery.parse_uv_python_list(output);

        // Should only have cpython version
        assert_eq!(versions.len(), 1);
        let UvPythonRow::Installed(info) = &versions[0] else {
            panic!("expected an installed row");
        };
        assert_eq!(info.version.to_string(), "3.12.2");
    }

    /// A listing with two installed builds in one series, ascending, plus a
    /// download row for the baseline.
    const ASCENDING_LISTING: &str = "cpython-3.11.5-linux-x86_64-gnu    /home/u/.local/share/uv/python/cpython-3.11.5-linux-x86_64-gnu/bin/python3.11\ncpython-3.11.14-linux-x86_64-gnu    /home/u/.local/share/uv/python/cpython-3.11.14-linux-x86_64-gnu/bin/python3.11\ncpython-3.11.14-linux-x86_64-gnu    <download available>\n";

    #[test]
    fn reports_newest_installed_in_series_not_first_row() {
        let discovery = UvPythonDiscovery::new();
        let versions = discovery.parse_uv_python_list(ASCENDING_LISTING);
        let checks = discovery.checks_from_versions(versions).unwrap();

        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].installed_version.to_string(), "3.11.14");
        assert!(!checks[0].has_update);
    }

    #[test]
    fn system_interpreter_is_not_reported_as_uv_managed() {
        let discovery = UvPythonDiscovery::new();
        let output = "cpython-3.12.2-linux-x86_64-gnu    /usr/bin/python3.12\ncpython-3.12.12-linux-x86_64-gnu    <download available>\n";
        let versions = discovery.parse_uv_python_list(output);
        let checks = discovery.checks_from_versions(versions).unwrap();

        assert_eq!(checks.len(), 1);
        assert!(!checks[0].python_info.is_uv_managed);

        let commands = generate_uv_python_upgrade_commands(&checks);
        assert_eq!(commands.len(), 2);
        assert!(matches!(commands[0], UpgradeCommand::Comment(_)));
        assert!(matches!(commands[1], UpgradeCommand::Command(_)));
    }

    #[test]
    fn uv_managed_path_is_recognised() {
        let discovery = UvPythonDiscovery::new();
        let versions = discovery.parse_uv_python_list(ASCENDING_LISTING);
        assert!(versions.iter().all(|row| match row {
            UvPythonRow::Installed(info) => info.is_uv_managed,
            UvPythonRow::Downloadable(_) => true,
            UvPythonRow::UnreadableVersion(_) => false,
        }));
    }

    #[test]
    fn listing_without_download_rows_is_an_error_not_up_to_date() {
        let discovery = UvPythonDiscovery::new();
        let output = "cpython-3.12.2-linux-x86_64-gnu    /usr/bin/python3.12\ncpython-3.12.99-linux-x86_64-gnu    some-marker\n";
        let versions = discovery.parse_uv_python_list(output);
        let err = discovery.checks_from_versions(versions).unwrap_err();
        assert!(matches!(err, UvPythonError::NoDownloadBaseline));
    }

    #[test]
    fn unreadable_python_version_is_reported_even_with_a_download_baseline() {
        let discovery = UvPythonDiscovery::new();
        let output = "cpython-unknown-linux-x86_64-gnu    /usr/bin/python3\ncpython-3.12.4-linux-x86_64-gnu    <download available>\n";
        let rows = discovery.parse_uv_python_list(output);
        let err = discovery.checks_from_versions(rows).unwrap_err();
        assert!(matches!(
            err,
            UvPythonError::UnreadableVersion { full_name }
                if full_name == "cpython-unknown-linux-x86_64-gnu"
        ));
    }

    #[test]
    fn unrecognised_rows_do_not_influence_latest() {
        let discovery = UvPythonDiscovery::new();
        let output = "cpython-3.12.2-linux-x86_64-gnu    /usr/bin/python3.12\ncpython-3.12.4-linux-x86_64-gnu    <download available>\ncpython-3.12.99-linux-x86_64-gnu    some-marker\n";
        let versions = discovery.parse_uv_python_list(output);
        let checks = discovery.checks_from_versions(versions).unwrap();
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].latest_version.to_string(), "3.12.4");
    }

    #[test]
    fn test_generate_upgrade_commands() {
        let checks = vec![
            UvPythonCheck {
                series: "3.11".to_string(),
                installed_version: Version::from_str("3.11.5").unwrap(),
                latest_version: Version::from_str("3.11.14").unwrap(),
                has_update: true,
                python_info: UvPythonInfo {
                    full_name: "cpython-3.11.5-linux-x86_64-gnu".to_string(),
                    version: Version::from_str("3.11.5").unwrap(),
                    path: None,
                    is_installed: true,
                    is_uv_managed: true,
                    implementation: "cpython".to_string(),
                },
            },
            UvPythonCheck {
                series: "3.12".to_string(),
                installed_version: Version::from_str("3.12.2").unwrap(),
                latest_version: Version::from_str("3.12.12").unwrap(),
                has_update: true,
                python_info: UvPythonInfo {
                    full_name: "cpython-3.12.2-linux-x86_64-gnu".to_string(),
                    version: Version::from_str("3.12.2").unwrap(),
                    path: None,
                    is_installed: true,
                    is_uv_managed: true,
                    implementation: "cpython".to_string(),
                },
            },
        ];

        let commands = generate_uv_python_upgrade_commands(&checks);
        assert_eq!(commands.len(), 2);

        match &commands[0] {
            UpgradeCommand::Command(cmd) => {
                assert_eq!(cmd.to_string(), "uv python install 3.11.14");
            }
            _ => panic!("Expected Command"),
        }

        match &commands[1] {
            UpgradeCommand::Command(cmd) => {
                assert_eq!(cmd.to_string(), "uv python install 3.12.12");
            }
            _ => panic!("Expected Command"),
        }
    }

    #[test]
    fn test_is_patch_update() {
        let check = UvPythonCheck {
            series: "3.11".to_string(),
            installed_version: Version::from_str("3.11.5").unwrap(),
            latest_version: Version::from_str("3.11.14").unwrap(),
            has_update: true,
            python_info: UvPythonInfo {
                full_name: "cpython-3.11.5-linux-x86_64-gnu".to_string(),
                version: Version::from_str("3.11.5").unwrap(),
                path: None,
                is_installed: true,
                is_uv_managed: true,
                implementation: "cpython".to_string(),
            },
        };

        assert!(check.is_patch_update());

        // No update
        let check_no_update = UvPythonCheck {
            series: "3.11".to_string(),
            installed_version: Version::from_str("3.11.14").unwrap(),
            latest_version: Version::from_str("3.11.14").unwrap(),
            has_update: false,
            python_info: UvPythonInfo {
                full_name: "cpython-3.11.14-linux-x86_64-gnu".to_string(),
                version: Version::from_str("3.11.14").unwrap(),
                path: None,
                is_installed: true,
                is_uv_managed: true,
                implementation: "cpython".to_string(),
            },
        };

        assert!(!check_no_update.is_patch_update());
    }

    // Severity now comes from the shared classifier, so a prerelease-to-release
    // move inside one series is a patch, and a lower-minor target is not an
    // update of any kind rather than a patch by accident of equal majors.
    #[test]
    fn patch_classification_matches_the_shared_definition() {
        let check = |installed: &str, latest: &str| UvPythonCheck {
            series: "3.11".to_string(),
            installed_version: Version::from_str(installed).unwrap(),
            latest_version: Version::from_str(latest).unwrap(),
            has_update: Version::from_str(latest).unwrap() > Version::from_str(installed).unwrap(),
            python_info: UvPythonInfo {
                full_name: "cpython-x".to_string(),
                version: Version::from_str(installed).unwrap(),
                path: None,
                is_installed: true,
                is_uv_managed: true,
                implementation: "cpython".to_string(),
            },
        };

        assert!(check("3.11.0-rc1", "3.11.0").is_patch_update());
        assert!(!check("3.11.14", "3.12.1").is_patch_update());
        assert!(!check("3.11.14", "3.11.5").is_patch_update());
    }
}
