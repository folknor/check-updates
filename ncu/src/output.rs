use crate::global::GlobalCheck;
use check_updates_core::output::render_global_versions;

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

        render_global_versions(
            "npm global:",
            checks,
            |package| (&package.name, package.installed_version.as_ref()),
            self.show_colors,
        );
    }
}
