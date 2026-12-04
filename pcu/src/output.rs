use crate::global::{GlobalCheck, Origin, python_series_key};
use crate::python::installed::UvPythonCheck;
use crate::python::interpreter::PythonSource;
use crate::python::releases::PythonSeries;
use crate::python::{LatestPython, PythonInfo};
use check_updates_core::output::render_global_versions;
use colored::Colorize;
use std::cmp::Ordering;
use std::collections::BTreeMap;

// Re-export TableRenderer from core for convenience
pub use check_updates_core::TableRenderer;

/// Renders global package check results grouped by source
pub struct GlobalTableRenderer {
    show_colors: bool,
}

impl GlobalTableRenderer {
    pub fn new(show_colors: bool) -> Self {
        Self { show_colors }
    }

    /// Render the global results table grouped by source
    pub fn render(&self, checks: &[GlobalCheck]) {
        if checks.is_empty() {
            return;
        }

        // Group ALL checks by source (not just those with updates)
        let mut uv_checks: Vec<&GlobalCheck> = Vec::new();
        let mut pipx_checks: Vec<&GlobalCheck> = Vec::new();
        let mut pip_by_python = BTreeMap::new();

        for check in checks {
            match &check.package.origin {
                Origin::Uv => uv_checks.push(check),
                Origin::Pipx { .. } => pipx_checks.push(check),
                Origin::PipUser { python_version } => {
                    pip_by_python
                        .entry(python_series_key(python_version))
                        .or_insert_with(Vec::new)
                        .push(check);
                }
            }
        }

        let mut first_group = true;

        // Render uv tools
        if !uv_checks.is_empty() {
            if !first_group {
                println!();
            }
            first_group = false;
            self.render_group_or_uptodate("uv tools:", &uv_checks);
        }

        // Render pipx
        if !pipx_checks.is_empty() {
            if !first_group {
                println!();
            }
            first_group = false;
            self.render_group_or_uptodate("pipx:", &pipx_checks);
        }

        // Render pip --user grouped by Python version
        for ((_, py_version), pip_checks) in &pip_by_python {
            if !first_group {
                println!();
            }
            first_group = false;
            let header = format!("pip --user (Python {py_version}):");
            self.render_group_or_uptodate(&header, pip_checks);
        }
    }

    fn render_group_or_uptodate(&self, header: &str, checks: &[&GlobalCheck]) {
        render_global_versions(
            header,
            checks.iter().copied(),
            |package| {
                let label = match &package.origin {
                    Origin::Pipx { environment } => environment,
                    _ => &package.name,
                };
                (label, package.installed_version.as_ref())
            },
            self.show_colors,
        );
    }
}

/// Renders uv-managed Python version checks
pub struct UvPythonTableRenderer {
    show_colors: bool,
}

impl UvPythonTableRenderer {
    pub fn new(show_colors: bool) -> Self {
        Self { show_colors }
    }

    /// Render the checked series. Prints nothing when no series was checked:
    /// "up to date" must not stand in for "nothing was compared".
    pub fn render(&self, checks: &[UvPythonCheck]) {
        if checks.is_empty() {
            return;
        }

        // Filter to only versions with updates
        let mut updates: Vec<&UvPythonCheck> = checks.iter().filter(|c| c.has_update).collect();

        println!(
            "uv Python installations (newest uv-managed build per series, else the system interpreter):"
        );

        if updates.is_empty() {
            println!("  Every checked series is up to date.");
            return;
        }

        // Calculate column widths in `char`s, to match the `{:<w$}` padding
        // below (`Formatter::pad` measures `chars().count()`).
        let max_series = updates
            .iter()
            .map(|c| c.series.to_string().chars().count())
            .max()
            .unwrap_or(0);
        let max_installed = updates
            .iter()
            .map(|c| c.installed_version.to_string().chars().count())
            .max()
            .unwrap_or(0);

        updates.sort_by_key(|check| check.series);

        for check in updates {
            let severity_str = if self.show_colors {
                if check.is_patch_update() {
                    "patch".green().to_string()
                } else {
                    "minor".yellow().to_string()
                }
            } else if check.is_patch_update() {
                "patch".to_string()
            } else {
                "minor".to_string()
            };

            println!(
                "  {:<series_w$}  {:>inst_w$} → {}  {}",
                check.series.to_string(),
                check.installed_version.to_string(),
                check.latest_version,
                severity_str,
                series_w = max_series,
                inst_w = max_installed,
            );
        }
    }
}

/// The one-line Python header printed above a report.
///
/// The label says where the interpreter was found, never that it is the
/// project's. Every answer the catalog can give has its own wording: "could not
/// check" never reads as "latest", and an interpreter ahead of uv's newest
/// build is not called current.
pub fn python_header(info: &PythonInfo) -> String {
    let current = &info.interpreter.version;
    let mut line = format!("Python {current}");
    match &info.interpreter.source {
        PythonSource::LocalEnvironment(path) => {
            line.push_str(&format!(" in {}", path.display().to_string().dimmed()));
        }
        PythonSource::ActiveEnvironment(path) => {
            line.push_str(&format!(
                " in active environment {}",
                path.display().to_string().dimmed()
            ));
        }
        PythonSource::OnPath(path) => {
            line.push_str(&format!(" at {}", path.display().to_string().dimmed()));
        }
    }

    let series = PythonSeries::of(current);
    match &info.latest {
        LatestPython::Unknown(reason) => {
            line.push_str(&format!(
                " ({})",
                format!("latest unknown: {reason}").dimmed()
            ));
        }
        LatestPython::Known { in_series, newest } => {
            match in_series
                .as_ref()
                .map(|latest| (latest, latest.cmp(current)))
            {
                Some((latest, Ordering::Greater)) => {
                    line.push_str(&format!(" ({} available)", latest.to_string().yellow()));
                }
                Some((_, Ordering::Equal)) => {
                    line.push_str(&format!(" (latest in {series} series)"));
                }
                Some((latest, Ordering::Less)) => {
                    line.push_str(&format!(
                        " (newer than uv's newest {series} build, {latest})"
                    ));
                }
                None => line.push_str(&format!(" (uv lists no eligible {series} build)")),
            }
            if let Some(newest) = newest
                && PythonSeries::of(newest) > series
                && newest > current
            {
                line.push_str(&format!(
                    "; Python {} is available via {}",
                    newest.to_string().yellow(),
                    "uv python install".cyan()
                ));
            }
        }
    }
    line
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::python::PythonUnknown;
    use crate::python::interpreter::Interpreter;
    use check_updates_core::Version;
    use std::path::PathBuf;
    use std::str::FromStr;

    fn header(current: &str, latest: LatestPython) -> String {
        colored::control::set_override(false);
        python_header(&PythonInfo {
            interpreter: Interpreter {
                version: Version::from_str(current).unwrap(),
                source: PythonSource::OnPath(PathBuf::from("/usr/bin/python3")),
                implementation: "cpython".to_string(),
                free_threaded: false,
            },
            latest,
        })
    }

    fn known(in_series: Option<&str>, newest: Option<&str>) -> LatestPython {
        LatestPython::Known {
            in_series: in_series.map(|v| Version::from_str(v).unwrap()),
            newest: newest.map(|v| Version::from_str(v).unwrap()),
        }
    }

    #[test]
    fn header_states_every_answer() {
        assert_eq!(
            header("3.12.2", known(Some("3.12.12"), Some("3.12.12"))),
            "Python 3.12.2 at /usr/bin/python3 (3.12.12 available)"
        );
        assert_eq!(
            header("3.11.14", known(Some("3.11.14"), Some("3.14.1"))),
            "Python 3.11.14 at /usr/bin/python3 (latest in 3.11 series); Python 3.14.1 is available via uv python install"
        );
        assert_eq!(
            header("3.14.1", known(Some("3.14.1"), Some("3.14.1"))),
            "Python 3.14.1 at /usr/bin/python3 (latest in 3.14 series)"
        );
        assert_eq!(
            header("3.12.13", known(Some("3.12.12"), Some("3.12.12"))),
            "Python 3.12.13 at /usr/bin/python3 (newer than uv's newest 3.12 build, 3.12.12)"
        );
        assert_eq!(
            header("3.8.20", known(None, Some("3.14.1"))),
            "Python 3.8.20 at /usr/bin/python3 (uv lists no eligible 3.8 build); Python 3.14.1 is available via uv python install"
        );
        assert_eq!(
            header(
                "3.12.2",
                LatestPython::Unknown(PythonUnknown::Unsupported("pypy".to_string()))
            ),
            "Python 3.12.2 at /usr/bin/python3 (latest unknown: Python release checks are unavailable for pypy)"
        );
    }
}
