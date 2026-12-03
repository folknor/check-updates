use crate::global::{GlobalCheck, Origin, python_series_key};
use crate::uv_python::UvPythonCheck;
use check_updates_core::output::render_global_versions;
use colored::Colorize;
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

    pub fn render(&self, checks: &[UvPythonCheck]) {
        if checks.is_empty() {
            return;
        }

        // Filter to only versions with updates
        let mut updates: Vec<&UvPythonCheck> = checks.iter().filter(|c| c.has_update).collect();

        println!("uv-managed Python installations:");

        if updates.is_empty() {
            println!("  All Python versions up to date.");
            return;
        }

        // Calculate column widths in `char`s, to match the `{:<w$}` padding
        // below (`Formatter::pad` measures `chars().count()`).
        let max_series = updates
            .iter()
            .map(|c| c.series.chars().count())
            .max()
            .unwrap_or(0);
        let max_installed = updates
            .iter()
            .map(|c| c.installed_version.to_string().chars().count())
            .max()
            .unwrap_or(0);

        // Print rows sorted by series
        updates.sort_by_key(|check| (check.installed_version.major, check.installed_version.minor));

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
                check.series,
                check.installed_version.to_string(),
                check.latest_version,
                severity_str,
                series_w = max_series,
                inst_w = max_installed,
            );
        }
    }
}
