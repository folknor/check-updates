//! What a run does with each checked declaration.
//!
//! One question - "will this run write this declaration, and at which
//! version?" - used to be answered separately by the table filter, the
//! skipped and blocked counts, the write selection, the `-uf` display copy and
//! the `-u` hint in each CLI. Here it is answered once per declaration, as a
//! [`Row`] planned for a [`View`], and every consumer reads the row.
//!
//! The decision itself is [`DependencyCheck::selected`]. A row adds the
//! displayed candidate (which differs under `-uf`), the blocker that explains
//! why the displayed version is not written, and whether any policy writes it.

use crate::Installed;
use crate::manifest::{DeclarationId, RequirementLocation, WriteReport, WriteStatus};
use crate::types::{Candidate, DependencyCheck, UpdateBlocker, UpdateMode, UpdateSeverity};
use crate::version::{Version, WritableSpec};
use serde::Serialize;
use std::collections::HashSet;
use std::hash::Hash;

const MODES: [UpdateMode; 3] = [UpdateMode::Patch, UpdateMode::Minor, UpdateMode::Latest];

/// Whether the run reports, or applies one update policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Report,
    Apply(UpdateMode),
}

impl View {
    pub fn from_flags(update: bool, mode: UpdateMode) -> Self {
        if update {
            Self::Apply(mode)
        } else {
            Self::Report
        }
    }
}

/// One declaration as this run presents and acts on it.
#[derive(Debug, Clone, Copy)]
pub struct Row<'a> {
    pub check: &'a DependencyCheck,
    pub view: View,
}

impl DependencyCheck {
    pub fn row(&self, view: View) -> Row<'_> {
        Row { check: self, view }
    }
}

impl<'a> Row<'a> {
    /// The version the row shows. Applying `--force` shows the forced
    /// candidate, because that is what the update writes; otherwise the
    /// preferred one.
    pub fn candidate(&self) -> Option<&'a Candidate> {
        let comparison = self.check.comparison()?;
        match self.view {
            View::Apply(UpdateMode::Latest) => comparison.forced(),
            _ => comparison.preferred(),
        }
    }

    pub fn target(&self) -> Option<&'a Version> {
        self.candidate().map(Candidate::version)
    }

    pub fn severity(&self) -> Option<UpdateSeverity> {
        self.candidate().and_then(Candidate::severity)
    }

    /// The edit this run submits to the writer. Only an applying run plans
    /// one.
    pub fn edit(&self) -> Option<(&'a RequirementLocation, &'a WritableSpec)> {
        match self.view {
            View::Report => None,
            View::Apply(mode) => self.check.edit(mode),
        }
    }

    /// Whether `mode` writes exactly the displayed version.
    pub fn writes_target(&self, mode: UpdateMode) -> bool {
        let syntax = self.check.syntax();
        self.target()
            .zip(self.check.selected(mode))
            .is_some_and(|(target, selected)| syntax.compare(target, selected.version()).is_eq())
    }

    /// Whether some policy selects an edit for the displayed version (the
    /// writer may still find it byte-identical). Independent of the blocker:
    /// a preferred major bump inside a wide range has a valid replacement and
    /// no blocker, yet the patch and minor policies decline its size and
    /// `--force` selects a different, newer version.
    pub fn updatable(&self) -> bool {
        MODES.into_iter().any(|mode| self.writes_target(mode))
    }

    /// Why no policy can write the displayed version.
    ///
    /// Declaration facts that hold for every policy come first (hash-pinned,
    /// unlocatable), then an unknown installed version, then the other
    /// declaration blockers. A displayed version with a replacement is not
    /// blocked, and neither is one that equals `latest` while `--force`
    /// writes it: withholding it is a policy choice, not a dead end.
    pub fn blocker(&self) -> Option<UpdateBlocker> {
        let candidate = self.candidate()?;
        let declaration_blocker = self.check.dependency.declaration_blocker();
        if matches!(
            declaration_blocker,
            Some(
                UpdateBlocker::HashPinned
                    | UpdateBlocker::Unlocatable
                    | UpdateBlocker::OutsideProject
            )
        ) {
            return declaration_blocker;
        }
        if matches!(self.check.installed, Installed::Unknown(_)) {
            return Some(UpdateBlocker::UnknownInstalled);
        }
        if declaration_blocker.is_some() {
            return declaration_blocker;
        }
        if self.check.current_version().is_none() {
            return Some(UpdateBlocker::MissingBaseline);
        }
        if candidate.spec().is_some() || self.writes_forced_target(candidate) {
            return None;
        }
        Some(UpdateBlocker::NoWritableTarget)
    }

    fn writes_forced_target(&self, candidate: &Candidate) -> bool {
        let syntax = self.check.syntax();
        self.check
            .selected(UpdateMode::Latest)
            .is_some_and(|forced| {
                syntax
                    .compare(forced.version(), candidate.version())
                    .is_eq()
            })
    }

    /// A newer release exists beyond the displayed version.
    pub fn has_newer_available(&self) -> bool {
        let syntax = self.check.syntax();
        self.check
            .latest()
            .zip(self.target())
            .is_some_and(|(latest, target)| syntax.compare(latest, target).is_gt())
    }

    /// The row has something to say in a report: an update, a withdrawn
    /// install, or no eligible release at all.
    pub fn needs_attention(&self) -> bool {
        match self.check.comparison() {
            None => false,
            Some(comparison) => {
                self.candidate().is_some()
                    || comparison.withdrawal().is_some()
                    || comparison.latest().is_none()
            }
        }
    }

    /// Whether the main table lists this row.
    ///
    /// A report lists failed lookups and rows that need attention. An
    /// applying run's table is headed "Dependencies updated:", so it lists
    /// only rows that planned an edit *and* whose declaration the writer
    /// reports as written - an interval shared with another row is not proof
    /// this row asked for the edit.
    pub fn in_table(&self, written: &HashSet<&DeclarationId>) -> bool {
        match self.view {
            View::Report => self.check.is_failed() || self.needs_attention(),
            View::Apply(_) => {
                self.edit().is_some()
                    && self
                        .check
                        .dependency
                        .declaration_id()
                        .is_some_and(|id| written.contains(id))
            }
        }
    }

    /// A policy skip: a displayed version with no blocker that this run's
    /// policy does not write.
    pub fn skipped(&self) -> bool {
        matches!(self.view, View::Apply(_))
            && self.candidate().is_some()
            && self.blocker().is_none()
            && self.edit().is_none()
    }

    /// The replacement text a write of `spec` puts in the manifest, as
    /// reported.
    ///
    /// Located declarations report what the writer would write, spelling
    /// included (Poetry drops `==`, conda keeps one `=`). Candidates are
    /// built only from replacements the location accepts, so the fallback
    /// to the requirement text serves unlocated declarations alone.
    fn replacement(&self, spec: Option<&'a WritableSpec>) -> Option<&'a str> {
        let spec = spec?;
        match &self.check.dependency.location {
            Some(location) => location.replacement(spec).ok(),
            None => Some(spec.requirement_text()),
        }
    }
}

/// Hand-written because most fields are computed from the plan.
///
/// `target`, `target_spec`, `severity` and `target_released_at` describe the
/// displayed candidate, so `-uf` reports the version it writes. `updatable`
/// says whether some policy selects an edit for that version; it is always
/// emitted, since a
/// consumer testing `updatable === false` must not have to distinguish false
/// from absent. `blocked_reason` appears only when there is one.
/// `check_failed` separates "we could not check" from a readable answer with
/// no eligible release, which has `latest: null` too.
impl Serialize for Row<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let check = self.check;
        let comparison = check.comparison();
        let candidate = self.candidate();
        let blocker = self.blocker();
        let withdrawal = check.withdrawal();
        let installed_released_at = comparison.and_then(|c| c.installed_released_at());
        let target_released_at = candidate.and_then(Candidate::released_at);
        let latest_released_at = comparison.and_then(|c| c.latest_released_at());
        let reason = check.installed.unknown();

        let optional = usize::from(withdrawal.is_some())
            + usize::from(installed_released_at.is_some())
            + usize::from(target_released_at.is_some())
            + usize::from(latest_released_at.is_some())
            + usize::from(blocker.is_some())
            + 2 * usize::from(reason.is_some());

        let mut state = serializer.serialize_struct("DependencyCheck", 11 + optional)?;
        state.serialize_field("dependency", &check.dependency)?;
        state.serialize_field("installed", &check.installed.version())?;
        state.serialize_field("installed_status", check.installed.status())?;
        if let Some(reason) = reason {
            state.serialize_field("installed_unknown_reason", reason.message())?;
            state.serialize_field("installed_unknown_kind", reason.kind())?;
        }
        state.serialize_field("in_range", &comparison.and_then(|c| c.in_range()))?;
        state.serialize_field("latest", &check.latest())?;
        state.serialize_field("target", &self.target())?;
        state.serialize_field(
            "target_spec",
            &self.replacement(candidate.and_then(Candidate::spec)),
        )?;
        state.serialize_field("severity", &self.severity())?;
        state.serialize_field(
            "force_spec",
            &self.replacement(
                comparison
                    .and_then(|c| c.forced())
                    .and_then(Candidate::spec),
            ),
        )?;
        state.serialize_field("updatable", &self.updatable())?;
        state.serialize_field("check_failed", &check.is_failed())?;
        if let Some(blocker) = blocker {
            state.serialize_field("blocked_reason", &blocker)?;
        }
        if let Some(withdrawal) = withdrawal {
            state.serialize_field("installed_withdrawal", &withdrawal)?;
        }
        if let Some(released_at) = installed_released_at {
            state.serialize_field("installed_released_at", released_at)?;
        }
        if let Some(released_at) = target_released_at {
            state.serialize_field("target_released_at", released_at)?;
        }
        if let Some(released_at) = latest_released_at {
            state.serialize_field("latest_released_at", released_at)?;
        }
        state.end()
    }
}

/// Every edit the rows plan, for the writer. All are submitted, so the writer
/// sees and rejects conflicting replacements of a shared interval.
pub fn planned_edits<'a>(
    rows: &'a [Row<'a>],
) -> impl Iterator<Item = (&'a RequirementLocation, &'a WritableSpec)> + 'a {
    rows.iter().filter_map(Row::edit)
}

/// Declarations whose bytes the writer changed.
pub fn written_declarations(report: Option<&WriteReport>) -> HashSet<&DeclarationId> {
    report
        .iter()
        .flat_map(|report| &report.outcomes)
        .filter(|outcome| matches!(outcome.status, WriteStatus::Written))
        .map(|outcome| &outcome.declaration)
        .collect()
}

/// Packages whose displayed update the policy skipped, and packages whose
/// displayed update no policy can write. A package with one skipped and one
/// blocked declaration counts once in each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tally {
    pub skipped: usize,
    pub blocked: usize,
}

impl Tally {
    /// `package` names the package a declaration resolves to; the CLIs that
    /// resolve registry aliases to one index pass that identity.
    pub fn count<'a, K: Eq + Hash>(
        rows: &[Row<'a>],
        package: impl Fn(&'a DependencyCheck) -> K,
    ) -> Self {
        let distinct = |keep: &dyn Fn(&Row<'a>) -> bool| {
            rows.iter()
                .filter(|row| keep(row))
                .map(|row| package(row.check))
                .collect::<HashSet<_>>()
                .len()
        };
        Self {
            skipped: distinct(&|row| row.skipped()),
            blocked: distinct(&|row| row.blocker().is_some()),
        }
    }
}

/// The policies that would write at least one of these rows, in flag order.
/// Computed over every listed row before display deduplication, since two
/// declarations that print identically can differ in which policies reach
/// them.
pub fn hint_policies(rows: &[&Row<'_>]) -> Vec<UpdateMode> {
    MODES
        .into_iter()
        .filter(|&mode| rows.iter().any(|row| row.check.selected(mode).is_some()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetch::{Registry, Release, package_info};
    use crate::installed::UnknownReason;
    use crate::types::{Dependency, Source};
    use crate::version::{RequirementSyntax, VersionSpec};
    use crate::{DependencyResolver, PackageInfo};
    use std::path::PathBuf;

    fn dependency(spec: &str) -> Dependency {
        Dependency {
            name: "demo".to_string(),
            version_spec: VersionSpec::parse(spec).expect("valid spec"),
            source_file: PathBuf::from("requirements.txt"),
            line_number: Some(1),
            location: crate::manifest::test_location(RequirementSyntax::Python),
            original_line: format!("demo{spec}"),
            manifest_key: None,
            section: None,
            source: Source::PyPi,
        }
    }

    fn releases(versions: &[&str]) -> PackageInfo {
        package_info(
            Registry::PyPi,
            "demo",
            versions.iter().map(|version| Release {
                version,
                published_at: None,
                withdrawal: None,
            }),
            true,
        )
        .expect("valid releases")
    }

    fn resolve(spec: &str, installed: &str, versions: &[&str]) -> DependencyCheck {
        DependencyResolver::new().resolve(
            &dependency(spec),
            &releases(versions),
            &Installed::Locked(installed.parse().expect("version")),
            RequirementSyntax::Python,
        )
    }

    fn version(text: &str) -> Version {
        text.parse().expect("version")
    }

    /// A preferred major bump inside a wide range has a valid replacement,
    /// so it is not blocked - but the patch and minor policies decline its
    /// size and `--force` writes a different version, so no policy writes
    /// what the row shows.
    #[test]
    fn a_shown_version_no_policy_writes_is_not_updatable() {
        let check = resolve(">=1.0.0,<3.0.0", "1.0.0", &["1.0.0", "2.1.0", "3.1.0"]);
        let report = check.row(View::Report);
        assert_eq!(report.target(), Some(&version("2.1.0")));
        assert_eq!(report.blocker(), None);
        assert!(!report.updatable());
        assert_eq!(hint_policies(&[&report]), vec![UpdateMode::Latest]);

        let patch = check.row(View::Apply(UpdateMode::Patch));
        assert!(patch.skipped());

        let forced = check.row(View::Apply(UpdateMode::Latest));
        assert_eq!(forced.target(), Some(&version("3.1.0")));
        assert!(forced.updatable());
        assert!(forced.edit().is_some());
    }

    /// The preferred version cannot be expressed, yet `--force` writes a
    /// newer one by raising the cap: the report row is blocked and the hint
    /// still offers `-uf`.
    #[test]
    fn a_blocked_preferred_target_keeps_the_forced_write() {
        // A lower bound cannot carry the local label, so the in-range
        // `1.1+cpu` has no replacement; raising the cap reaches `2.1`.
        let check = resolve(">=1.0,<2.0", "1.0", &["1.0", "1.1+cpu", "2.1"]);
        let report = check.row(View::Report);
        assert_eq!(report.target(), Some(&version("1.1+cpu")));
        assert_eq!(report.blocker(), Some(UpdateBlocker::NoWritableTarget));
        assert!(!report.updatable());
        assert_eq!(hint_policies(&[&report]), vec![UpdateMode::Latest]);

        let forced = check.row(View::Apply(UpdateMode::Latest));
        assert_eq!(forced.target(), Some(&version("2.1")));
        assert_eq!(forced.blocker(), None);
        assert!(forced.edit().is_some());
    }

    /// When updating to latest, JSON names that target and its blocker.
    #[test]
    fn a_forced_target_without_a_replacement_reports_its_blocker() {
        let check = resolve(">=1.0,<1.5", "1.4.0", &["1.4.0", "1.5.0rc1"]);
        let forced = check.row(View::Apply(UpdateMode::Latest));
        assert!(forced.edit().is_none());
        let json = serde_json::to_value(forced).expect("row serializes");
        assert_eq!(json["target"], "1.5.0rc1");
        assert!(json["target_spec"].is_null());
        assert_eq!(json["blocked_reason"], "no-writable-target");
        assert_eq!(json["updatable"], false);
    }

    /// Withholding a force-only rewrite of the same version is a policy
    /// choice, not a blocker.
    #[test]
    fn a_force_only_rewrite_of_the_shown_version_is_not_blocked() {
        let check = resolve(">=2.0,<2.2", "2.1.4", &["2.1.4", "2.3.0"]);
        let report = check.row(View::Report);
        assert_eq!(report.target(), Some(&version("2.3.0")));
        assert_eq!(report.blocker(), None);
        assert!(report.updatable());
        assert!(check.row(View::Apply(UpdateMode::Minor)).skipped());
    }

    #[test]
    fn current_and_failed_rows_are_not_updatable() {
        let current = resolve(">=2.3.3", "2.3.3", &["2.3.3"]);
        let row = current.row(View::Report);
        assert!(row.target().is_none());
        assert!(!row.updatable());
        assert!(!row.needs_attention());

        let failed = DependencyCheck::lookup_failed(
            &dependency(">=2.3.3"),
            Installed::Locked(version("2.3.3")),
        );
        let row = failed.row(View::Report);
        assert!(!row.updatable());
        assert_eq!(row.blocker(), None);
        assert!(row.in_table(&HashSet::new()));
        assert!(
            !failed
                .row(View::Apply(UpdateMode::Patch))
                .in_table(&HashSet::new())
        );

        let json = serde_json::to_value(row).expect("row serializes");
        assert_eq!(json["check_failed"], true);
        assert_eq!(json["updatable"], false);
        assert!(json["latest"].is_null());
        assert!(json["target"].is_null());
    }

    /// `-uf` must not display a downgrade: with nothing newer installed than
    /// latest, there is no candidate to retarget.
    #[test]
    fn forcing_never_shows_a_downgrade() {
        let check = resolve(">=1.0", "2.0", &["1.0", "1.9"]);
        let forced = check.row(View::Apply(UpdateMode::Latest));
        assert!(forced.target().is_none());
        assert!(forced.edit().is_none());
    }

    #[test]
    fn an_unknown_install_is_blocked_and_never_written() {
        let check = DependencyResolver::new().resolve(
            &dependency(">=1.0"),
            &releases(&["1.0", "2.0"]),
            &Installed::Unknown(UnknownReason::Redirected("override".to_string())),
            RequirementSyntax::Python,
        );
        for view in [View::Report, View::Apply(UpdateMode::Latest)] {
            let row = check.row(view);
            assert_eq!(row.target(), Some(&version("2.0")));
            assert_eq!(row.blocker(), Some(UpdateBlocker::UnknownInstalled));
            assert!(row.edit().is_none());
            assert!(!row.updatable());
        }
    }

    #[test]
    fn counts_key_on_the_package_and_split_skips_from_blocks() {
        let skipped = resolve(">=1.0.0,<3.0.0", "1.0.0", &["1.0.0", "2.1.0", "3.1.0"]);
        let blocked = resolve(">=1.0,<1.5", "1.4.0", &["1.4.0", "1.5.0rc1"]);
        let checks = [skipped.clone(), skipped, blocked];
        let rows: Vec<_> = checks
            .iter()
            .map(|check| check.row(View::Apply(UpdateMode::Patch)))
            .collect();
        let tally = Tally::count(&rows, |check| {
            check.dependency.package_id().name.to_string()
        });
        assert_eq!(
            tally,
            Tally {
                skipped: 1,
                blocked: 1
            }
        );
    }

    /// Two declarations that print the same row can differ in which policies
    /// reach them; the hint is the union over both.
    #[test]
    fn the_hint_unions_rows_that_print_alike() {
        let capped = resolve(">=1.0.0,<1.0.1", "1.0.0", &["1.0.0", "1.0.1"]);
        let open = resolve(">=1.0.0,<2.0.0", "1.0.0", &["1.0.0", "1.0.1"]);
        let capped_row = capped.row(View::Report);
        let open_row = open.row(View::Report);
        assert_eq!(capped_row.target(), open_row.target());
        assert_eq!(hint_policies(&[&capped_row]), vec![UpdateMode::Latest]);
        assert_eq!(hint_policies(&[&capped_row, &open_row]), MODES.to_vec());
    }
}
