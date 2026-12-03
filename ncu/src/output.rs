use crate::global::{GlobalCheck, Origin};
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

        // `Origin` has a single variant, `Npm`, and discovery only ever
        // reads `npm ls -g`, so every check belongs to one group. The grouping
        // map and the `first_group` blank-line bookkeeping that used to live
        // here had nothing to separate - hence the `let _ = first_group;` that
        // was needed to silence the unused-assignment warning.
        //
        // Multi-source globals (pnpm/yarn global installs) would be a real
        // feature, but it is a discovery feature first: the grouping is the
        // trivial half and belongs with the code that produces a second source,
        // not ahead of it. Restore the separator logic then, modelled on
        // `ccu::output::GlobalTableRenderer::render`, which does have three
        // sources and does need it.
        let npm_checks: Vec<&GlobalCheck> = checks
            .iter()
            .filter(|c| c.package.origin == Origin::Npm)
            .collect();

        if !npm_checks.is_empty() {
            self.render_group_or_uptodate("npm global:", &npm_checks);
        }
    }

    fn render_group_or_uptodate(&self, header: &str, checks: &[&GlobalCheck]) {
        render_global_versions(
            header,
            checks.iter().copied(),
            |package| (&package.name, package.installed_version.as_ref()),
            self.show_colors,
        );
    }
}
