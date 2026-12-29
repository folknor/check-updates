pub use crate::installed::Installed;
use crate::manifest::{DeclarationId, RequirementLocation};
use crate::version::{RequirementSyntax, Version, VersionSpec, WritableSpec};
use serde::Serialize;
use std::path::PathBuf;

/// The upstream package identity within an ecosystem.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PackageId<S, N> {
    pub source: S,
    pub name: N,
}

/// The package source established by the declaration parser.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Source {
    CratesIo,
    CargoRegistry(String),
    CargoRegistryIndex,
    InvalidCargoRegistry,
    PyPi,
    Npm,
    Conda,
    Direct,
    AlternateRegistry,
    AmbiguousRegistry,
}

impl Source {
    pub fn registry_label(&self) -> Option<&str> {
        match self {
            Self::CargoRegistry(alias) => Some(alias),
            _ => None,
        }
    }

    /// The requirement syntax of declarations resolved against this source.
    ///
    /// `None` for the variants pcu and ncu share (`Direct`, `AlternateRegistry`,
    /// `AmbiguousRegistry`): they name provenance, not an ecosystem, and no
    /// tool builds a check row for them.
    pub fn syntax(&self) -> Option<RequirementSyntax> {
        match self {
            Self::CratesIo
            | Self::CargoRegistry(_)
            | Self::CargoRegistryIndex
            | Self::InvalidCargoRegistry => Some(RequirementSyntax::Cargo),
            Self::Npm => Some(RequirementSyntax::Npm),
            Self::PyPi | Self::Conda => Some(RequirementSyntax::Python),
            Self::Direct | Self::AlternateRegistry | Self::AmbiguousRegistry => None,
        }
    }
}

/// A dependency as parsed from a file (generic across ecosystems)
#[derive(Debug, Clone)]
pub struct Dependency {
    /// Upstream package name on the registry (crates.io / PyPI / npm).
    /// For renamed/aliased deps this is the real package, not the local key.
    pub name: String,
    /// Version specification as parsed. Reported as `spec`, rendered in the
    /// source's requirement syntax.
    pub version_spec: VersionSpec,
    /// Source file this dependency was found in
    pub source_file: PathBuf,
    /// One-based display line, when known.
    pub line_number: Option<usize>,
    /// Parser-proven source interval for write-back. Not reported.
    pub location: Option<RequirementLocation>,
    /// Original declaration text. Requirements parsers can retain the joined
    /// logical line so options on continuations are available during resolution.
    /// Its meaning is parser-private, so it is not reported.
    pub original_line: String,
    /// Local table key when it differs from `name` - i.e. a Cargo.toml
    /// `local_alias = { package = "real-name", ... }` rename. `None` when
    /// the manifest key already matches the upstream name.
    pub manifest_key: Option<String>,
    /// Manifest section this dependency was declared in, verbatim as it appears
    /// in the source file: `"dependencies"` / `"devDependencies"` /
    /// `"peerDependencies"` / `"optionalDependencies"` for package.json,
    /// `"dependencies"` / `"dev-dependencies"` / `"build-dependencies"` (with a
    /// `target.<cfg>.` prefix where applicable) for Cargo.toml, and the
    /// requirements file or PEP 621 table for Python.
    pub section: Option<String>,
    /// The source the declaration selects. Reported as `registry`, only when
    /// it names one.
    pub source: Source,
}

/// Hand-written because `spec` is rendered in the syntax of `source`, a
/// sibling field a derive's `serialize_with` cannot see.
impl Serialize for Dependency {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let registry = self.source.registry_label();
        let optional = usize::from(self.line_number.is_some())
            + usize::from(self.manifest_key.is_some())
            + usize::from(self.section.is_some())
            + usize::from(registry.is_some());
        let spec = match self.source.syntax() {
            Some(syntax) => self.version_spec.render(syntax),
            None => self.version_spec.to_string(),
        };

        let mut state = serializer.serialize_struct("Dependency", 3 + optional)?;
        state.serialize_field("name", &self.name)?;
        state.serialize_field("spec", &spec)?;
        state.serialize_field("source_file", &self.source_file)?;
        if let Some(line_number) = self.line_number {
            state.serialize_field("line_number", &line_number)?;
        }
        if let Some(manifest_key) = &self.manifest_key {
            state.serialize_field("manifest_key", manifest_key)?;
        }
        if let Some(section) = &self.section {
            state.serialize_field("section", section)?;
        }
        if let Some(registry) = registry {
            state.serialize_field("registry", registry)?;
        }
        state.end()
    }
}

impl Dependency {
    pub fn declaration_id(&self) -> Option<&DeclarationId> {
        self.location.as_ref().map(RequirementLocation::id)
    }

    pub fn package_id(&self) -> PackageId<&Source, &str> {
        PackageId {
            source: &self.source,
            name: &self.name,
        }
    }

    /// Rewrite restrictions known from the parsed declaration itself.
    pub fn declaration_blocker(&self) -> Option<UpdateBlocker> {
        if self.section.is_none() && has_pip_hash(&self.original_line) {
            return Some(UpdateBlocker::HashPinned);
        }

        if self
            .location
            .as_ref()
            .is_some_and(|loc| loc.outside_project)
        {
            return Some(UpdateBlocker::OutsideProject);
        }
        match &self.version_spec {
            VersionSpec::Complex(_) => Some(UpdateBlocker::UnmodellableSpec),
            VersionSpec::Any => Some(UpdateBlocker::UnconstrainedSpec),
            _ if !self
                .location
                .as_ref()
                .is_some_and(RequirementLocation::is_writable) =>
            {
                Some(UpdateBlocker::Unlocatable)
            }
            _ => None,
        }
    }
}

/// Detect pip hash options in a logical requirement line.
pub fn has_pip_hash(line: &str) -> bool {
    line.split_whitespace()
        .take_while(|token| !token.starts_with('#'))
        .any(|token| token == "--hash" || token.starts_with("--hash="))
}

/// A registry answer with release metadata and the client's prerelease setting.
pub type PackageInfo = crate::fetch::Releases;

/// Severity of an update
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateSeverity {
    Major,
    Minor,
    Patch,
}

/// Update policy selected by the command-line flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateMode {
    Patch,
    Minor,
    Latest,
}

impl UpdateMode {
    pub fn from_flags(minor: bool, force: bool) -> Self {
        if force {
            Self::Latest
        } else if minor {
            Self::Minor
        } else {
            Self::Patch
        }
    }
}

/// Why a reported target has no writable replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum UpdateBlocker {
    /// The declared constraint parsed to [`VersionSpec::Complex`]: a real
    /// constraint the parser cannot model (an npm hyphen range, `1.x`, a
    /// space-separated AND, a `||` union, a multi-clause PEP 440 specifier).
    /// It is reported, never rewritten - a rewrite would have to discard the
    /// part that was not understood.
    UnmodellableSpec,
    /// The declaration names no version at all (`*`, or an empty spec). There
    /// is nothing to rewrite, and inventing a constraint the user did not write
    /// is a semantic change, not an update.
    UnconstrainedSpec,
    /// The spec is modellable, but no writable target spec was produced - the
    /// resolver could not express the target in the declaration's own form.
    NoWritableTarget,
    /// The installed version could not be proven (see [`Installed::Unknown`]),
    /// so there is no baseline to compute a safe rewrite from. The row still
    /// names latest. Overrides or several plausible matches can leave even a
    /// freshly generated lock ambiguous.
    UnknownInstalled,
    /// No locked version and no declared floor.
    MissingBaseline,
    /// The parser has no proven requirement span for writing.
    Unlocatable,
    /// The manifest resolves outside the project directory.
    OutsideProject,
    /// A pip requirement carries artifact hashes for its existing version.
    HashPinned,
}

impl UpdateBlocker {
    /// Short marker for the table's last column. Kept bracketed and lowercase
    /// so it cannot be mistaken for a severity.
    pub fn marker(self) -> &'static str {
        match self {
            UpdateBlocker::UnmodellableSpec => "[not updatable: spec]",
            UpdateBlocker::UnconstrainedSpec => "[not updatable: no constraint]",
            UpdateBlocker::NoWritableTarget => "[not updatable: no target]",
            UpdateBlocker::MissingBaseline => "[not updatable: no baseline]",
            UpdateBlocker::UnknownInstalled => "[not updatable: installed unknown]",
            UpdateBlocker::OutsideProject => "[not updatable: outside project]",
            UpdateBlocker::Unlocatable => "[not updatable: declaration unlocated]",
            UpdateBlocker::HashPinned => "[not updatable: hash pinned]",
        }
    }

    /// One-line reason, printed once per distinct blocker below the table
    /// rather than on every row, so a table full of unmodellable npm ranges
    /// does not become a table full of repeated prose.
    pub fn explanation(self) -> &'static str {
        match self {
            UpdateBlocker::UnmodellableSpec => {
                "the declared constraint could not be modelled, so -u leaves it alone even with --force; update it by hand"
            }
            UpdateBlocker::UnconstrainedSpec => {
                "the declaration pins no version, so there is nothing for -u to rewrite"
            }
            UpdateBlocker::NoWritableTarget => {
                "the target could not be expressed in this declaration's own syntax, so the update leaves it alone"
            }
            UpdateBlocker::OutsideProject => "the manifest resolves outside the project directory",
            UpdateBlocker::Unlocatable => {
                "the parser could not locate the declaration for write-back"
            }
            UpdateBlocker::HashPinned => {
                "the requirement has artifact hashes; regenerate the requirement and its hashes together"
            }
            UpdateBlocker::MissingBaseline => {
                "there is no locked version or declared floor to update from"
            }
            UpdateBlocker::UnknownInstalled => {
                "the installed version could not be established, so -u leaves this declaration unchanged"
            }
        }
    }
}

/// The outcome of checking one declaration against its registry.
///
/// What the run *does* with it - which version a row shows, whether a policy
/// writes it, why not - is not stored here. It is planned per update policy
/// by [`DependencyCheck::row`] (see `crate::plan`), so every consumer of that
/// answer (table, JSON, counts, writer, hint) reads the same decision.
///
/// The fields are not public: the comparison was computed for exactly this
/// declaration and baseline, so swapping either afterwards would pair a
/// validated replacement with an interval or a baseline it was never checked
/// against.
#[derive(Debug, Clone)]
pub struct DependencyCheck {
    pub(crate) dependency: Dependency,
    pub(crate) installed: Installed,
    pub(crate) lookup: Lookup,
}

/// Whether the registry answered for a declaration.
///
/// A failed lookup keeps a row of its own because the alternative is worse:
/// the CLIs used to drop a dependency whose fetch failed, so it was absent
/// from the table *and* from the JSON `checks` array, and a consumer could not
/// tell "up to date" from "we could not check". A failed row has no
/// comparison at all, so it has no target, is never written, and is counted
/// as neither a skipped nor a blocked update.
///
/// The failure's reason is not copied here. It is reported once per package
/// in the run's fetch failures (JSON `errors`), which also carry per-registry
/// attribution and the complete unreadable-versions list; every failed row
/// must have such an entry.
#[derive(Debug, Clone)]
pub enum Lookup {
    Failed,
    Answered(Box<Comparison>),
}

/// A readable registry answer compared against a declaration. Built only by
/// [`crate::DependencyResolver::resolve`], so its fields cannot be set into a
/// combination the resolver never produces.
#[derive(Debug, Clone)]
pub struct Comparison {
    pub(crate) in_range: Option<Version>,
    pub(crate) latest: Option<Version>,
    pub(crate) latest_released_at: Option<String>,
    pub(crate) installed_released_at: Option<String>,
    pub(crate) withdrawal: Option<crate::fetch::Withdrawal>,
    pub(crate) preferred: Option<Candidate>,
    pub(crate) forced: Option<Candidate>,
}

impl Comparison {
    /// The latest version this dependency can move to while staying within
    /// the spirit of its constraint.
    ///
    /// For a bounded spec that is the maximum version the spec accepts. For an
    /// unbounded floor (`>=`, `>`) it is the newest release in the major series
    /// the dependency is on, because every published version satisfies such a
    /// spec and the unrestricted answer would just repeat `latest`. See
    /// `DependencyResolver::calculate_in_range` for the full reasoning.
    pub fn in_range(&self) -> Option<&Version> {
        self.in_range.as_ref()
    }

    /// Highest eligible registry release. `None` is a readable answer with
    /// zero eligible targets, not a failed lookup.
    pub fn latest(&self) -> Option<&Version> {
        self.latest.as_ref()
    }

    /// ISO-8601 publish date of `latest` (registry data).
    pub fn latest_released_at(&self) -> Option<&str> {
        self.latest_released_at.as_deref()
    }

    /// ISO-8601 publish date of the installed version (registry data).
    pub fn installed_released_at(&self) -> Option<&str> {
        self.installed_released_at.as_deref()
    }

    /// Registry withdrawal of the verified installed release, when known.
    pub fn withdrawal(&self) -> Option<crate::fetch::Withdrawal> {
        self.withdrawal
    }

    /// The update the patch and minor policies aim at: `in_range` when it is
    /// newer than the current version, else `latest` when that is. With no
    /// current version (unknown installed, or a declaration with no floor)
    /// it is `latest`, with no severity and no replacement.
    pub fn preferred(&self) -> Option<&Candidate> {
        self.preferred.as_ref()
    }

    /// The update `--force` aims at: `latest`, present exactly when there is
    /// a preferred update. Never a downgrade, because `latest` is at least the
    /// preferred version whenever one exists.
    pub fn forced(&self) -> Option<&Candidate> {
        self.forced.as_ref()
    }
}

/// One version a declaration could move to, with what moving there means.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub(crate) version: Version,
    pub(crate) severity: Option<UpdateSeverity>,
    pub(crate) released_at: Option<String>,
    pub(crate) spec: Option<WritableSpec>,
}

impl Candidate {
    pub fn version(&self) -> &Version {
        &self.version
    }

    /// The size of the move from the current version. `None` when there is
    /// no current version to measure from.
    pub fn severity(&self) -> Option<UpdateSeverity> {
        self.severity
    }

    /// ISO-8601 publish date (registry data).
    pub fn released_at(&self) -> Option<&str> {
        self.released_at.as_deref()
    }

    /// The validated replacement admitting this version, which the
    /// declaration's own location also accepts. `None` when the declaration
    /// cannot express the version, carries a declaration blocker, or has no
    /// current version to rewrite from.
    pub fn spec(&self) -> Option<&WritableSpec> {
        self.spec.as_ref()
    }
}

impl DependencyCheck {
    /// A check for a dependency the registry never answered for.
    pub fn lookup_failed(dependency: &Dependency, installed: Installed) -> Self {
        Self {
            dependency: dependency.clone(),
            installed,
            lookup: Lookup::Failed,
        }
    }

    /// The declaration that was checked.
    pub fn dependency(&self) -> &Dependency {
        &self.dependency
    }

    /// What is known about the installed version.
    pub fn installed(&self) -> &Installed {
        &self.installed
    }

    pub fn is_failed(&self) -> bool {
        matches!(self.lookup, Lookup::Failed)
    }

    pub fn comparison(&self) -> Option<&Comparison> {
        match &self.lookup {
            Lookup::Failed => None,
            Lookup::Answered(comparison) => Some(comparison),
        }
    }

    pub fn latest(&self) -> Option<&Version> {
        self.comparison().and_then(Comparison::latest)
    }

    pub fn withdrawal(&self) -> Option<crate::fetch::Withdrawal> {
        self.comparison().and_then(Comparison::withdrawal)
    }

    /// The candidate this policy writes, if any. This is the only place the
    /// write decision is made; [`Self::edit`], the planned rows, the counts
    /// and the hint all read it.
    ///
    /// Nothing is written for a failed lookup, an unknown installed version
    /// (no baseline to rewrite from), or a declaration blocker. The patch
    /// policy takes a patch-sized preferred update, the minor policy a patch
    /// or minor one, both through the replacement that keeps a range's upper
    /// bound; the latest policy takes the forced candidate.
    pub fn selected(&self, mode: UpdateMode) -> Option<&Candidate> {
        let comparison = self.comparison()?;
        if matches!(self.installed, Installed::Unknown(_))
            || self.dependency.declaration_blocker().is_some()
        {
            return None;
        }
        let candidate = match mode {
            UpdateMode::Latest => comparison.forced()?,
            UpdateMode::Patch | UpdateMode::Minor => {
                let preferred = comparison.preferred()?;
                match (mode, preferred.severity) {
                    (_, Some(UpdateSeverity::Patch))
                    | (UpdateMode::Minor, Some(UpdateSeverity::Minor)) => preferred,
                    _ => return None,
                }
            }
        };
        candidate.spec.is_some().then_some(candidate)
    }

    /// The manifest edit this policy plans: the parser-proven location and
    /// the replacement for it.
    pub fn edit(&self, mode: UpdateMode) -> Option<(&RequirementLocation, &WritableSpec)> {
        let spec = self.selected(mode)?.spec()?;
        Some((self.dependency.location.as_ref()?, spec))
    }

    /// The ordering of this declaration's ecosystem. Only registry-resolved
    /// rows are checked; the shared non-registry sources never get one.
    pub fn syntax(&self) -> RequirementSyntax {
        self.dependency
            .source
            .syntax()
            .unwrap_or(RequirementSyntax::Python)
    }

    /// The version comparisons start from. See [`Installed::current`].
    pub fn current_version(&self) -> Option<&Version> {
        self.installed.current(&self.dependency.version_spec)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetch::{Registry, Release, package_info};
    use crate::plan::View;

    fn dependency(spec: VersionSpec) -> Dependency {
        Dependency {
            name: "dirs".to_string(),
            version_spec: spec,
            source_file: PathBuf::from("Cargo.toml"),
            line_number: Some(1),
            location: crate::manifest::test_location(RequirementSyntax::Cargo),
            original_line: "dirs = \"6.0.0\"".to_string(),
            manifest_key: None,
            source: crate::types::Source::CratesIo,
            section: Some("dependencies".to_string()),
        }
    }

    fn resolve_with(
        dependency: &Dependency,
        installed: &str,
        versions: &[&str],
    ) -> DependencyCheck {
        let syntax = dependency
            .source
            .syntax()
            .expect("registry source has a syntax");
        let info = package_info(
            Registry::Sparse,
            &dependency.name,
            versions.iter().map(|version| Release {
                version,
                published_at: None,
                withdrawal: None,
            }),
            false,
        )
        .expect("valid releases");
        crate::DependencyResolver::new().resolve(
            dependency,
            &info,
            &Installed::Locked(installed.parse().expect("version")),
            syntax,
        )
    }

    /// Installed 6.0.0 under `^6.0.0`, with one release of the given size.
    fn check(severity: UpdateSeverity) -> DependencyCheck {
        let next = match severity {
            UpdateSeverity::Patch => "6.0.1",
            UpdateSeverity::Minor => "6.1.0",
            UpdateSeverity::Major => "7.0.0",
        };
        resolve_with(
            &dependency(VersionSpec::Caret(Version::new(6, 0, 0))),
            "6.0.0",
            &["6.0.0", next],
        )
    }

    fn blocker(check: &DependencyCheck) -> Option<UpdateBlocker> {
        check.row(View::Report).blocker()
    }

    #[test]
    fn json_specs_use_the_declaration_syntax() {
        let cases = [
            (Source::Npm, RequirementSyntax::Npm, "4.18.2", "4.19.0"),
            (
                Source::CratesIo,
                RequirementSyntax::Cargo,
                "=4.18.2",
                "=4.19.0",
            ),
            (
                Source::PyPi,
                RequirementSyntax::Python,
                "==4.18.2",
                "==4.19.0",
            ),
        ];
        for (source, syntax, spec, target_spec) in cases {
            let mut dependency = dependency(VersionSpec::Pinned(Version::new(4, 18, 2)));
            dependency.source = source;
            dependency.location = crate::manifest::test_location(syntax);
            let row = resolve_with(&dependency, "4.18.2", &["4.18.2", "4.19.0"]);

            let json = serde_json::to_value(row.row(View::Report)).expect("a row serializes");
            assert_eq!(json["dependency"]["spec"], spec);
            assert_eq!(json["target_spec"], target_spec);
            assert_eq!(json["force_spec"], target_spec);
            assert_eq!(json["updatable"], true);
        }

        let range = VersionSpec::Range {
            min: Version::new(1, 0, 0),
            max: Version::new(2, 0, 0),
        };
        assert_eq!(range.render(RequirementSyntax::Npm), ">=1.0.0 <2.0.0");
        assert_eq!(range.render(RequirementSyntax::Cargo), ">=1.0.0, <2.0.0");
        assert_eq!(range.render(RequirementSyntax::Python), ">=1.0.0,<2.0.0");
    }

    #[test]
    fn force_takes_precedence_over_minor() {
        assert_eq!(UpdateMode::from_flags(false, false), UpdateMode::Patch);
        assert_eq!(UpdateMode::from_flags(true, false), UpdateMode::Minor);
        assert_eq!(UpdateMode::from_flags(false, true), UpdateMode::Latest);
        assert_eq!(UpdateMode::from_flags(true, true), UpdateMode::Latest);
    }

    #[test]
    fn major_update_is_skipped_unless_forced() {
        let major = check(UpdateSeverity::Major);
        assert!(major.selected(UpdateMode::Patch).is_none());
        assert!(major.selected(UpdateMode::Minor).is_none());
        assert!(major.selected(UpdateMode::Latest).is_some());
    }

    #[test]
    fn minor_update_needs_include_minor() {
        let minor = check(UpdateSeverity::Minor);
        assert!(minor.selected(UpdateMode::Patch).is_none());
        assert!(minor.selected(UpdateMode::Minor).is_some());
    }

    #[test]
    fn patch_update_always_applies() {
        let patch = check(UpdateSeverity::Patch);
        for mode in [UpdateMode::Patch, UpdateMode::Minor, UpdateMode::Latest] {
            assert!(patch.edit(mode).is_some(), "{mode:?}");
        }
    }

    /// A major update is withheld by policy and `-uf` writes it, so it is not
    /// blocked; an unmodellable spec survives `-uf`, so it is.
    #[test]
    fn severity_filtering_is_not_a_blocker() {
        let major = check(UpdateSeverity::Major);
        assert!(major.selected(UpdateMode::Patch).is_none());
        assert_eq!(blocker(&major), None);
        assert!(major.row(View::Apply(UpdateMode::Patch)).skipped());
    }

    #[test]
    fn complex_spec_is_blocked_as_unmodellable() {
        let complex = resolve_with(
            &dependency(VersionSpec::Complex("1.2.3 - 2.3.4".to_string())),
            "6.0.0",
            &["6.0.0", "7.0.0"],
        );
        let row = complex.row(View::Report);
        assert!(row.target().is_some(), "the row still shows a target");
        assert!(
            complex.selected(UpdateMode::Latest).is_none(),
            "and -uf will not write it"
        );
        assert_eq!(row.blocker(), Some(UpdateBlocker::UnmodellableSpec));
    }

    #[test]
    fn unconstrained_spec_is_its_own_reason() {
        let any = resolve_with(&dependency(VersionSpec::Any), "6.0.0", &["6.0.0", "6.0.1"]);
        assert_eq!(blocker(&any), Some(UpdateBlocker::UnconstrainedSpec));
        assert!(any.selected(UpdateMode::Latest).is_none());
    }

    #[test]
    fn up_to_date_row_is_never_blocked() {
        let current = resolve_with(
            &dependency(VersionSpec::Caret(Version::new(6, 0, 0))),
            "6.0.0",
            &["6.0.0"],
        );
        let row = current.row(View::Report);
        assert!(row.target().is_none());
        assert_eq!(row.blocker(), None);
    }

    /// The serialized shape - `updatable` plus an optional `blocked_reason` -
    /// is what a `--json` consumer reads. The invariants it depends on are
    /// pinned here, including distinct update blocker messages.
    #[test]
    fn blocker_reasons_are_distinguishable() {
        let all = [
            UpdateBlocker::UnmodellableSpec,
            UpdateBlocker::UnconstrainedSpec,
            UpdateBlocker::NoWritableTarget,
            UpdateBlocker::UnknownInstalled,
            UpdateBlocker::MissingBaseline,
            UpdateBlocker::Unlocatable,
            UpdateBlocker::OutsideProject,
            UpdateBlocker::HashPinned,
        ];

        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert_ne!(a.marker(), b.marker(), "markers must not collide");
                assert_ne!(
                    a.explanation(),
                    b.explanation(),
                    "explanations must not collide"
                );
            }
        }
    }

    /// The whole point of the failed-check row: it exists, it offers nothing,
    /// and it is neither writable nor counted as a withheld update.
    #[test]
    fn a_failed_check_offers_nothing_and_is_not_an_update() {
        let installed = Version::new(6, 0, 0);
        let failed = DependencyCheck::lookup_failed(
            &dependency(VersionSpec::Caret(installed.clone())),
            Installed::Locked(installed.clone()),
        );
        let row = failed.row(View::Apply(UpdateMode::Latest));

        assert!(failed.is_failed());
        assert!(row.target().is_none());
        assert!(failed.selected(UpdateMode::Latest).is_none());
        assert_eq!(row.blocker(), None, "not a blocked update");
        assert!(!row.skipped());
        assert!(!row.has_newer_available());
        assert_eq!(failed.latest(), None, "no registry answer to give");
        assert_eq!(
            failed.current_version(),
            Some(&installed),
            "what we did know survives"
        );
    }

    #[test]
    fn a_failed_check_reports_no_latest_without_an_installed_version() {
        let failed = DependencyCheck::lookup_failed(
            &dependency(VersionSpec::Any),
            Installed::without_lock(Ok(())),
        );
        assert_eq!(failed.latest(), None);
        assert_eq!(failed.current_version(), None);
    }

    /// An upper bound is not a current version. `<3.0.0` used to report 3.0.0
    /// as current when nothing was locked, so a registry latest of 2.0.0 looked
    /// like a downgrade and the row showed no update.
    #[test]
    fn an_upper_bound_is_never_the_current_version() {
        for spec in [
            VersionSpec::LessThan(Version::new(3, 0, 0)),
            VersionSpec::Maximum(Version::new(3, 0, 0)),
            VersionSpec::NotEqual(Version::new(3, 0, 0)),
        ] {
            let row =
                DependencyCheck::lookup_failed(&dependency(spec), Installed::without_lock(Ok(())));
            assert_eq!(row.current_version(), None);
        }
    }

    /// Unknown resolution has no current version even when the declaration
    /// names a floor: an unmodelled override may have installed below it.
    #[test]
    fn unknown_resolution_has_no_current_version() {
        let dependency = dependency(VersionSpec::Caret(Version::new(6, 0, 0)));
        let mut row = DependencyCheck::lookup_failed(
            &dependency,
            Installed::Unknown(crate::installed::UnknownReason::ConsumerMissing(
                "no importer".to_string(),
            )),
        );
        assert_eq!(row.current_version(), None);
        assert_eq!(
            row.installed
                .unknown()
                .map(crate::installed::UnknownReason::kind),
            Some("consumer_missing")
        );
        assert_eq!(row.installed.unknown_reason(), Some("no importer"));
        row.installed = Installed::without_lock(Ok(()));
        assert_eq!(row.current_version(), Some(&Version::new(6, 0, 0)));
    }
}
