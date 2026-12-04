//! Installed Pythons uv knows about, and a verdict for each series.

use super::releases::{
    INVENTORY, MANAGED_ROOT, PythonCatalog, PythonSeries, UvListEntry, UvPythonError, parse_listing,
};
use check_updates_core::global::{CommandLine, UpgradeCommand};
use check_updates_core::{DependencyResolver, UpdateSeverity, Version};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// An installed interpreter from `uv python list --only-installed`.
#[derive(Debug, Clone, Serialize)]
pub struct UvPythonInfo {
    /// uv's key for the build (e.g., "cpython-3.11.5-linux-x86_64-gnu")
    pub full_name: String,
    /// Python version (e.g., "3.11.5")
    pub version: Version,
    /// The interpreter as uv lists it
    pub path: Option<PathBuf>,
    /// Always true: only installed interpreters become rows. Kept for the
    /// global JSON, which has always carried it.
    pub is_installed: bool,
    /// Whether the interpreter, with every symlink resolved, lives in uv's own
    /// Python directory (`uv python dir`). A `/usr/bin/python3.12` row is a
    /// system interpreter: `uv python install` adds a separate uv copy rather
    /// than upgrading it, so the distinction has to survive into the output.
    pub is_uv_managed: bool,
    /// Python implementation; only default CPython builds are checked.
    pub implementation: String,
}

/// The verdict for one series: its representative installation against the
/// newest eligible build in the same series.
#[derive(Debug, Clone, Serialize)]
pub struct UvPythonCheck {
    pub series: PythonSeries,
    pub installed_version: Version,
    /// Newest eligible build in this series from uv's download catalog
    pub latest_version: Version,
    pub has_update: bool,
    pub python_info: UvPythonInfo,
}

impl UvPythonCheck {
    /// Is the move a patch update?
    ///
    /// Asks [`DependencyResolver::calculate_severity`], the one definition of
    /// the classification, which agrees with the `Ord` that decided
    /// `has_update`.
    pub fn is_patch_update(&self) -> bool {
        DependencyResolver::calculate_severity(
            Some(&self.installed_version),
            Some(&self.latest_version),
        ) == Some(UpdateSeverity::Patch)
    }
}

/// The checked series, and why any series could not be checked.
#[derive(Debug, Default)]
pub struct InstalledPythons {
    pub checks: Vec<UvPythonCheck>,
    pub diagnostics: Vec<String>,
}

/// Check every series that has an installed CPython against uv's catalog.
///
/// A machine without uv contributes nothing. Every other failure is an error,
/// never an empty answer: an empty answer reads as "all up to date".
pub fn check_installed_pythons(
    include_prerelease: bool,
) -> Result<InstalledPythons, UvPythonError> {
    let inventory = match INVENTORY.stdout() {
        Ok(stdout) => parse_listing(INVENTORY.display(), stdout)?,
        Err(UvPythonError::NotInstalled) => return Ok(InstalledPythons::default()),
        Err(e) => return Err(e),
    };
    if !inventory.iter().any(UvListEntry::is_default_cpython) {
        return Ok(InstalledPythons::default());
    }
    let root = managed_root()?;
    let installed = installations(&inventory, |path| owned_by(&root, path))?;
    let catalog = PythonCatalog::load(include_prerelease)?;
    Ok(verdicts(installed, &catalog))
}

fn managed_root() -> Result<PathBuf, UvPythonError> {
    let stdout = MANAGED_ROOT.stdout()?;
    let root = stdout.trim_end_matches(['\r', '\n']);
    if root.is_empty() {
        return Err(UvPythonError::Malformed {
            command: MANAGED_ROOT.display(),
            detail: "empty output".to_string(),
        });
    }
    std::fs::canonicalize(root).map_err(|e| UvPythonError::OwnershipUnknown {
        path: root.to_string(),
        detail: e.to_string(),
    })
}

/// Is `path` inside the managed root once every symlink is resolved?
///
/// uv lists links into its directory (`~/.local/bin/python3.12`) as well as the
/// installations themselves; resolving the whole chain classifies the link by
/// what it runs. A path that cannot be resolved has unknown ownership, which is
/// an error rather than "system": guessing would pick the wrong representative
/// for the series and print the wrong advice.
fn owned_by(root: &Path, listed: &str) -> Result<bool, UvPythonError> {
    let path = expand_display_path(listed);
    let resolved = std::fs::canonicalize(&path).map_err(|e| UvPythonError::OwnershipUnknown {
        path: listed.to_string(),
        detail: e.to_string(),
    })?;
    Ok(resolved.starts_with(root))
}

/// uv displays paths for people: under the working directory they are
/// relative, and some versions abbreviate the home directory to `~`.
fn expand_display_path(listed: &str) -> PathBuf {
    if let Some(rest) = listed.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    let path = PathBuf::from(listed);
    if path.is_relative()
        && let Ok(cwd) = std::env::current_dir()
    {
        return cwd.join(path);
    }
    path
}

fn installations(
    inventory: &[UvListEntry],
    is_managed: impl Fn(&str) -> Result<bool, UvPythonError>,
) -> Result<Vec<UvPythonInfo>, UvPythonError> {
    let mut installed = Vec::new();
    for entry in inventory.iter().filter(|entry| entry.is_default_cpython()) {
        let Some(path) = &entry.path else {
            continue;
        };
        installed.push(UvPythonInfo {
            full_name: entry.key.clone(),
            version: entry.parsed_version()?,
            path: Some(PathBuf::from(path)),
            is_installed: true,
            is_uv_managed: is_managed(path)?,
            implementation: "cpython".to_string(),
        });
    }
    Ok(installed)
}

/// One verdict per series.
///
/// The representative is the newest uv-managed build in the series, or the
/// newest system interpreter when uv manages none there: a newer system
/// Python must not hide an outdated managed one, since only the managed one
/// is what `uv python install` upgrades. A series whose catalog has no
/// eligible build gets a diagnostic, not a row and not "up to date".
fn verdicts(installed: Vec<UvPythonInfo>, catalog: &PythonCatalog) -> InstalledPythons {
    let mut representatives: BTreeMap<PythonSeries, UvPythonInfo> = BTreeMap::new();
    for python in installed {
        let series = PythonSeries::of(&python.version);
        match representatives.get(&series) {
            Some(existing)
                if (existing.is_uv_managed, &existing.version)
                    >= (python.is_uv_managed, &python.version) => {}
            _ => {
                representatives.insert(series, python);
            }
        }
    }

    let mut result = InstalledPythons::default();
    for (series, python) in representatives {
        match catalog.newest_in_series(&python.version) {
            Some(latest) => result.checks.push(UvPythonCheck {
                series,
                installed_version: python.version.clone(),
                has_update: latest > python.version,
                latest_version: latest,
                python_info: python,
            }),
            None => result.diagnostics.push(format!(
                "uv Python {series}: uv lists no eligible {series} build to compare installed {} with",
                python.version
            )),
        }
    }
    result
}

/// Upgrade commands for the outdated series.
pub fn generate_uv_python_upgrade_commands(checks: &[UvPythonCheck]) -> Vec<UpgradeCommand> {
    let mut commands = Vec::new();
    for check in checks.iter().filter(|c| c.has_update) {
        if !check.python_info.is_uv_managed {
            // The series has only a system interpreter that uv found on PATH.
            // `uv python install` will not upgrade it - it installs a separate
            // uv-managed copy - so say so instead of implying an in-place upgrade.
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
    use std::str::FromStr;

    fn v(s: &str) -> Version {
        Version::from_str(s).unwrap()
    }

    fn catalog(versions: &[&str], include_prerelease: bool) -> PythonCatalog {
        let rows: Vec<_> = versions
            .iter()
            .map(|version| {
                format!(
                    r#"{{"key":"cpython-{version}-linux-x86_64-gnu","version":"{version}","path":null,"url":"u"}}"#
                )
            })
            .collect();
        PythonCatalog::from_json(&format!("[{}]", rows.join(",")), include_prerelease).unwrap()
    }

    fn inventory(json: &str) -> Vec<UvListEntry> {
        parse_listing("test", json).unwrap()
    }

    /// Paths under `/uv/` count as managed in these fixtures.
    fn fixture_owner(path: &str) -> Result<bool, UvPythonError> {
        Ok(path.starts_with("/uv/"))
    }

    fn info(version: &str, managed: bool) -> UvPythonInfo {
        UvPythonInfo {
            full_name: format!("cpython-{version}-linux-x86_64-gnu"),
            version: v(version),
            path: Some(PathBuf::from(if managed {
                "/uv/python"
            } else {
                "/usr/bin/python3"
            })),
            is_installed: true,
            is_uv_managed: managed,
            implementation: "cpython".to_string(),
        }
    }

    #[test]
    fn inventory_keeps_default_cpython_installs_only() {
        let rows = inventory(
            r#"[
            {"key":"cpython-3.13.0+freethreaded-linux-x86_64-gnu","version":"3.13.0","path":"/uv/ft","url":null},
            {"key":"pypy-3.10.14-linux-x86_64-gnu","version":"3.10.14","path":"/usr/bin/pypy","url":null},
            {"key":"cpython-3.12.2-linux-x86_64-gnu","version":"3.12.2","path":"/usr/bin/python3.12","url":null},
            {"key":"cpython-3.11.5-linux-x86_64-gnu","version":"3.11.5","path":"/uv/cpython-3.11.5/bin/python3.11","url":null}
        ]"#,
        );
        let installed = installations(&rows, fixture_owner).unwrap();
        assert_eq!(installed.len(), 2);
        assert!(!installed[0].is_uv_managed);
        assert!(installed[1].is_uv_managed);
    }

    #[test]
    fn unknown_ownership_is_an_error_not_system() {
        let rows = inventory(
            r#"[{"key":"cpython-3.12.2-linux-x86_64-gnu","version":"3.12.2","path":"/gone","url":null}]"#,
        );
        let err = installations(&rows, |path| {
            Err(UvPythonError::OwnershipUnknown {
                path: path.to_string(),
                detail: "missing".to_string(),
            })
        })
        .unwrap_err();
        assert!(matches!(err, UvPythonError::OwnershipUnknown { .. }));
    }

    #[test]
    fn unreadable_installed_version_is_reported() {
        let rows = inventory(
            r#"[{"key":"cpython-unknown-linux-x86_64-gnu","version":"unknown","path":"/usr/bin/python3","url":null}]"#,
        );
        assert!(matches!(
            installations(&rows, fixture_owner),
            Err(UvPythonError::UnreadableVersion { key }) if key == "cpython-unknown-linux-x86_64-gnu"
        ));
    }

    #[test]
    fn reports_newest_installed_in_series() {
        let result = verdicts(
            vec![info("3.11.5", true), info("3.11.14", true)],
            &catalog(&["3.11.14"], false),
        );
        assert_eq!(result.checks.len(), 1);
        assert_eq!(result.checks[0].installed_version.to_string(), "3.11.14");
        assert!(!result.checks[0].has_update);
    }

    #[test]
    fn a_newer_system_python_does_not_hide_an_outdated_managed_one() {
        let result = verdicts(
            vec![info("3.12.12", false), info("3.12.10", true)],
            &catalog(&["3.12.11"], false),
        );
        assert_eq!(result.checks.len(), 1);
        assert!(result.checks[0].python_info.is_uv_managed);
        assert_eq!(result.checks[0].installed_version.to_string(), "3.12.10");
        assert!(result.checks[0].has_update);
    }

    #[test]
    fn system_only_series_gets_separate_copy_advice() {
        let result = verdicts(vec![info("3.12.2", false)], &catalog(&["3.12.12"], false));
        let commands = generate_uv_python_upgrade_commands(&result.checks);
        assert_eq!(commands.len(), 2);
        assert!(matches!(commands[0], UpgradeCommand::Comment(_)));
        assert!(
            matches!(&commands[1], UpgradeCommand::Command(c) if c.to_string() == "uv python install 3.12.12")
        );
    }

    #[test]
    fn installed_ahead_of_the_catalog_is_not_an_update() {
        let result = verdicts(vec![info("3.12.13", false)], &catalog(&["3.12.12"], false));
        assert!(!result.checks[0].has_update);
    }

    #[test]
    fn a_series_without_an_eligible_build_is_a_diagnostic() {
        let result = verdicts(
            vec![info("3.14.0b1", true), info("3.13.1", true)],
            &catalog(&["3.13.5", "3.14.1a1"], false),
        );
        assert_eq!(result.checks.len(), 1);
        assert_eq!(result.checks[0].series.to_string(), "3.13");
        assert_eq!(result.diagnostics.len(), 1);
        assert!(result.diagnostics[0].contains("3.14"));
    }

    #[test]
    fn pre_release_flag_reaches_the_table() {
        let installed = || vec![info("3.14.0rc1", true)];
        let without = verdicts(installed(), &catalog(&["3.14.0rc1", "3.14.1a1"], false));
        assert!(!without.checks[0].has_update);
        let with = verdicts(installed(), &catalog(&["3.14.0rc1", "3.14.1a1"], true));
        assert_eq!(with.checks[0].latest_version.to_string(), "3.14.1a1");
    }

    #[test]
    fn series_are_ordered_numerically() {
        let result = verdicts(
            vec![info("3.10.1", true), info("3.9.1", true)],
            &catalog(&["3.9.20", "3.10.15"], false),
        );
        let series: Vec<_> = result.checks.iter().map(|c| c.series.to_string()).collect();
        assert_eq!(series, ["3.9", "3.10"]);
    }

    // Severity comes from the shared classifier, so a prerelease-to-release
    // move inside one series is a patch, and a lower target is not an update.
    #[test]
    fn patch_classification_matches_the_shared_definition() {
        let check = |installed: &str, latest: &str| UvPythonCheck {
            series: PythonSeries::of(&v(installed)),
            installed_version: v(installed),
            latest_version: v(latest),
            has_update: v(latest) > v(installed),
            python_info: info(installed, true),
        };
        assert!(check("3.11.5", "3.11.14").is_patch_update());
        assert!(!check("3.11.14", "3.11.14").is_patch_update());
        assert!(check("3.11.0-rc1", "3.11.0").is_patch_update());
        assert!(!check("3.11.14", "3.12.1").is_patch_update());
        assert!(!check("3.11.14", "3.11.5").is_patch_update());
    }

    #[test]
    fn json_keeps_its_field_names_and_series_as_text() {
        let result = verdicts(vec![info("3.11.5", true)], &catalog(&["3.11.14"], false));
        let json = serde_json::to_value(&result.checks[0]).unwrap();
        assert_eq!(json["series"], "3.11");
        assert_eq!(json["latest_version"], "3.11.14");
        assert_eq!(json["python_info"]["is_uv_managed"], true);
    }
}
