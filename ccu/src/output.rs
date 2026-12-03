use crate::global::{GlobalCheck, Origin};
use check_updates_core::output::render_global_versions;
use colored::Colorize;

// Re-export TableRenderer from core for convenience
pub use check_updates_core::TableRenderer;

/// Stand-in for a git hash we could not read, and the width the hash column is
/// padded to. Seven characters, matching the short hash shown for packages we
/// could read.
const MISSING_HASH: &str = "???????";

/// Renders global cargo crate check results
pub struct GlobalTableRenderer {
    show_colors: bool,
}

impl GlobalTableRenderer {
    pub fn new(show_colors: bool) -> Self {
        Self { show_colors }
    }

    /// Render the global results grouped by source type
    pub fn render(&self, checks: &[GlobalCheck]) {
        let registry_checks: Vec<&GlobalCheck> = checks
            .iter()
            .filter(|c| matches!(c.package.origin, Origin::Registry))
            .collect();
        let other_registry_checks: Vec<&GlobalCheck> = checks
            .iter()
            .filter(|c| matches!(c.package.origin, Origin::OtherRegistry))
            .collect();
        let git_checks: Vec<&GlobalCheck> = checks
            .iter()
            .filter(|c| matches!(c.package.origin, Origin::Git { .. }))
            .collect();
        let path_checks: Vec<&GlobalCheck> = checks
            .iter()
            .filter(|c| matches!(c.package.origin, Origin::Path { .. }))
            .collect();

        let mut first_group = true;

        if !registry_checks.is_empty() {
            first_group = false;
            self.render_registry_group("crates.io:", &registry_checks);
        }

        if !other_registry_checks.is_empty() {
            if !first_group {
                println!();
            }
            first_group = false;
            self.render_registry_group("alternate registries:", &other_registry_checks);
        }

        if !git_checks.is_empty() {
            if !first_group {
                println!();
            }
            first_group = false;
            self.render_commits_group("git:", &git_checks, true);
        }

        if !path_checks.is_empty() {
            if !first_group {
                println!();
            }
            self.render_commits_group("local:", &path_checks, false);
        }
    }

    fn render_registry_group(&self, header: &str, checks: &[&GlobalCheck]) {
        render_global_versions(
            header,
            checks.iter().copied(),
            |package| (&package.name, package.installed_version.as_ref()),
            self.show_colors,
        );
    }

    /// Render a group that shows commits behind (used for both git and path sources)
    fn render_commits_group(&self, header: &str, checks: &[&GlobalCheck], show_hash: bool) {
        // A failed check is shown alongside real updates: leaving it out would
        // let "All packages up to date." cover a package we could not check.
        let updates: Vec<&&GlobalCheck> = checks
            .iter()
            .filter(|c| c.verdict.needs_attention())
            .collect();

        println!("{header}");

        if updates.is_empty() {
            println!("  All packages up to date.");
        } else {
            self.render_commits_rows(&updates, show_hash);
        }
    }

    fn render_commits_rows(&self, checks: &[&&GlobalCheck], show_hash: bool) {
        // Counted in chars to match the formatting width.
        let max_name = checks
            .iter()
            .map(|c| c.package.name.chars().count())
            .max()
            .unwrap_or(0);

        let mut sorted = checks.to_vec();
        sorted.sort_by_key(|a| a.package.name.to_lowercase());

        for check in sorted {
            let mut status_parts: Vec<String> = Vec::new();

            if let Some(reason) = check.verdict.reason() {
                let unknown = format!("could not check: {reason}");
                if self.show_colors {
                    status_parts.push(unknown.dimmed().to_string());
                } else {
                    status_parts.push(unknown);
                }
            }

            if let Some(n) = check.verdict.commits_behind()
                && n > 0
            {
                let subject = match check.package.origin {
                    Origin::Path { .. } => "checkout ",
                    _ => "",
                };
                let unit = if n == 1 { "commit" } else { "commits" };
                let behind_str = format!("{subject}{n} {unit} behind");
                if self.show_colors {
                    status_parts.push(behind_str.yellow().to_string());
                } else {
                    status_parts.push(behind_str);
                }
            }

            if check.verdict.dirty() == Some(true) {
                let dirty = "dirty";
                if self.show_colors {
                    status_parts.push(dirty.red().to_string());
                } else {
                    status_parts.push(dirty.to_string());
                }
            }

            let status = status_parts.join(", ");

            if show_hash {
                let hash_str = match &check.package.origin {
                    Origin::Git { git_hash, .. } => git_hash.as_deref(),
                    _ => None,
                }
                .map(|hash| hash.char_indices().nth(7).map_or(hash, |(i, _)| &hash[..i]))
                .unwrap_or(MISSING_HASH);

                // Padded like every other column. The truncation above caps the
                // hash at 7 chars and the placeholder is 7 chars, so this is a
                // no-op for well-formed input - but a hash shorter than 7 chars
                // in `.crates.toml` would otherwise shift the status column of
                // that one row left and leave the group ragged.
                let row = format!(
                    "  {:<name_w$}  {:<hash_w$}  {}",
                    check.package.name,
                    hash_str,
                    status,
                    name_w = max_name,
                    hash_w = MISSING_HASH.chars().count(),
                );
                println!("{}", row.trim_end());
            } else {
                let row = format!(
                    "  {:<name_w$}  {}",
                    check.package.name,
                    status,
                    name_w = max_name,
                );
                println!("{}", row.trim_end());
            }
        }
    }
}
