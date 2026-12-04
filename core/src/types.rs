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
    /// names latest; reinstalling or fixing the lock file makes it writable.
    UnknownInstalled,
    /// The parser has no proven requirement span for writing.
    Unlocatable,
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
            UpdateBlocker::UnknownInstalled => "[not updatable: installed unknown]",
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
            UpdateBlocker::Unlocatable => {
                "the parser could not locate the declaration for write-back"
            }
            UpdateBlocker::HashPinned => {
                "the requirement has artifact hashes; regenerate the requirement and its hashes together"
            }
            UpdateBlocker::UnknownInstalled => {
                "the installed version could not be read from the lock file, so the row is compared against latest and -u leaves it alone; reinstall to refresh the lock file"
            }
        }
    }
}

/// Result of checking a dependency for updates
#[derive(Debug, Clone)]
pub struct DependencyCheck {
    /// The original dependency
    pub dependency: Dependency,
    /// What is known about the installed version
    pub installed: Installed,
    /// The latest version this dependency can move to while staying within the
    /// spirit of its constraint.
    ///
    /// For a bounded spec that is the maximum version the spec accepts. For an
    /// unbounded floor (`>=`, `>`) it is the newest release in the major series
    /// the dependency is on, because every published version satisfies such a
    /// spec and the unrestricted answer would just repeat `latest`. See
    /// `DependencyResolver::calculate_in_range` for the full reasoning.
    pub in_range: Option<Version>,
    /// Highest eligible registry release, when one exists.
    pub latest: Option<Version>,
    /// The target version for display (in_range if available, else latest)
    pub target: Option<Version>,
    /// The validated replacement that admits `target` under the patch and
    /// minor policies (which keep a range's upper bound)
    pub target_spec: Option<WritableSpec>,
    /// The severity of the update (based on installed -> target)
    pub severity: Option<UpdateSeverity>,
    /// The validated replacement that admits `latest` under `--force`
    pub force_spec: Option<WritableSpec>,
    /// Registry withdrawal of the verified installed release, when known.
    pub installed_withdrawal: Option<crate::fetch::Withdrawal>,
    /// ISO-8601 publish date of the installed version (registry data).
    ///
    /// Omitted from the report when absent; the omission is implemented by the
    /// hand-written `Serialize` below rather than by a `skip_serializing_if`
    /// attribute, which a manual impl does not read.
    pub installed_released_at: Option<String>,
    /// ISO-8601 publish date of the target version (registry data). Omitted
    /// from the report when absent.
    pub target_released_at: Option<String>,
    /// ISO-8601 publish date of the latest version (registry data). Omitted
    /// from the report when absent.
    pub latest_released_at: Option<String>,
    /// True when the registry never answered for this dependency, so nothing
    /// below `dependency` and `installed` was actually resolved.
    ///
    /// Such a row exists because the alternative is worse: the CLIs used to
    /// drop a dependency whose fetch failed, so it was absent from the table
    /// *and* from the JSON `checks` array, and a consumer could not tell "up to
    /// date" from "we could not check". A failed check carries `target: None`,
    /// so it has no update, is never written by `-u`, and is counted as neither
    /// a skipped nor a blocked update - the only thing it claims is that it was
    /// asked about and got no answer.
    ///
    /// Consumers must not read `has_update: false` on such a row as "up to
    /// date". A successful lookup can also have no eligible latest release.
    pub check_failed: bool,
}

/// Hand-written rather than derived so the report carries `updatable` and
/// `blocked_reason`, which are computed from the other fields.
///
/// A derive cannot express that: serde has no "virtual field" attribute
/// outside `remote` derive. The alternative - storing the answer in a real
/// field - would add a member to a struct that is constructed in several
/// crates, and the blocker is a pure function of data already present, so
/// there is nothing to store. `updatable` is always emitted (a consumer
/// testing `row.updatable === false` must not have to distinguish false from
/// absent, which in JSON-consuming languages is the same falsy value);
/// `blocked_reason` appears only when there is one. A row with no target is
/// trivially `updatable: true` - nothing is being withheld from it.
impl Serialize for DependencyCheck {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let blocker = self.update_blocker();
        let optional = usize::from(self.installed_withdrawal.is_some())
            + usize::from(self.installed_released_at.is_some())
            + usize::from(self.target_released_at.is_some())
            + usize::from(self.latest_released_at.is_some())
            + usize::from(blocker.is_some());

        let reason = self.installed.unknown();
        let optional = optional + 2 * usize::from(reason.is_some());

        let mut state = serializer.serialize_struct("DependencyCheck", 11 + optional)?;
        state.serialize_field("dependency", &self.dependency)?;
        state.serialize_field("installed", &self.installed.version())?;
        state.serialize_field("installed_status", self.installed.status())?;
        if let Some(reason) = reason {
            state.serialize_field("installed_unknown_reason", reason.message())?;
            state.serialize_field("installed_unknown_kind", reason.kind())?;
        }
        state.serialize_field("in_range", &self.in_range)?;
        state.serialize_field("latest", &self.reported_latest())?;
        state.serialize_field("target", &self.target)?;
        state.serialize_field("target_spec", &self.replacement(self.target_spec.as_ref()))?;
        state.serialize_field("severity", &self.severity)?;
        state.serialize_field("force_spec", &self.replacement(self.force_spec.as_ref()))?;
        state.serialize_field("updatable", &blocker.is_none())?;
        state.serialize_field("check_failed", &self.check_failed)?;
        if let Some(blocker) = blocker {
            state.serialize_field("blocked_reason", &blocker)?;
        }
        if let Some(withdrawal) = self.installed_withdrawal {
            state.serialize_field("installed_withdrawal", &withdrawal)?;
        }
        if let Some(released_at) = &self.installed_released_at {
            state.serialize_field("installed_released_at", released_at)?;
        }
        if let Some(released_at) = &self.target_released_at {
            state.serialize_field("target_released_at", released_at)?;
        }
        if let Some(released_at) = &self.latest_released_at {
            state.serialize_field("latest_released_at", released_at)?;
        }
        state.end()
    }
}

impl DependencyCheck {
    /// A check for a dependency the registry never answered for.
    pub fn unchecked(dependency: &Dependency, installed: Installed) -> Self {
        Self {
            dependency: dependency.clone(),
            installed,
            in_range: None,
            latest: None,
            target: None,
            target_spec: None,
            severity: None,
            force_spec: None,
            installed_withdrawal: None,
            installed_released_at: None,
            target_released_at: None,
            latest_released_at: None,
            check_failed: true,
        }
    }

    /// The replacement text a write of `spec` puts in the manifest, as reported.
    ///
    /// Located declarations report what the writer would write, spelling
    /// included (Poetry drops `==`, conda keeps one `=`); a candidate the
    /// writer would refuse reports nothing rather than text it never writes.
    /// Whether the candidate is written at all is up to the update policy.
    fn replacement<'a>(&self, spec: Option<&'a WritableSpec>) -> Option<&'a str> {
        let spec = spec?;
        match &self.dependency.location {
            Some(location) => location.replacement(spec).ok(),
            None => Some(spec.requirement_text()),
        }
    }

    pub fn reported_latest(&self) -> Option<&Version> {
        self.latest.as_ref()
    }

    pub fn needs_attention(&self) -> bool {
        self.has_update() || self.installed_withdrawal.is_some() || self.latest.is_none()
    }

    /// Check if this dependency has any update available
    pub fn has_update(&self) -> bool {
        self.target.is_some()
    }

    /// Select the validated replacement for this update policy.
    pub fn writable_spec(&self, mode: UpdateMode) -> Option<&WritableSpec> {
        if self.check_failed
            || matches!(self.installed, Installed::Unknown(_))
            || self.dependency.declaration_blocker().is_some()
        {
            return None;
        }
        match (mode, self.severity) {
            (UpdateMode::Latest, _) => self.force_spec.as_ref().filter(|spec| {
                self.latest
                    .as_ref()
                    .is_some_and(|latest| spec.targets(latest))
            }),
            (_, Some(UpdateSeverity::Patch)) | (UpdateMode::Minor, Some(UpdateSeverity::Minor)) => {
                let target = self.target.as_ref()?;
                self.target_spec
                    .as_ref()
                    .filter(|spec| spec.targets(target))
            }
            _ => None,
        }
    }

    /// Whether this policy selects a validated replacement.
    pub fn will_update(&self, mode: UpdateMode) -> bool {
        self.writable_spec(mode).is_some()
    }

    /// Explain why the displayed target has no writable replacement.
    ///
    /// A force-only rewrite of the same target is a policy restriction,
    /// because the declaration can express that target under `--force`.
    pub fn update_blocker(&self) -> Option<UpdateBlocker> {
        let target = self.target.as_ref()?;
        if self.check_failed {
            return None;
        }
        let declaration_blocker = self.dependency.declaration_blocker();
        if matches!(
            declaration_blocker,
            Some(UpdateBlocker::HashPinned | UpdateBlocker::Unlocatable)
        ) {
            return declaration_blocker;
        }
        if matches!(self.installed, Installed::Unknown(_)) {
            return Some(UpdateBlocker::UnknownInstalled);
        }
        if declaration_blocker.is_some() {
            return declaration_blocker;
        }

        if self
            .target_spec
            .as_ref()
            .is_some_and(|spec| spec.targets(target))
            || (self
                .latest
                .as_ref()
                .is_some_and(|latest| target.original == latest.original)
                && self.will_update(UpdateMode::Latest))
        {
            return None;
        }
        Some(UpdateBlocker::NoWritableTarget)
    }

    /// Whether the displayed target has no rewrite blocker.
    pub fn is_actionable(&self) -> bool {
        self.update_blocker().is_none()
    }

    /// Check if there's a newer version available beyond the target
    pub fn has_newer_available(&self) -> bool {
        if self.check_failed {
            return false;
        }
        // Only registry-resolved rows reach here; the shared non-registry
        // sources are unchecked and returned above.
        let syntax = self
            .dependency
            .source
            .syntax()
            .unwrap_or(RequirementSyntax::Python);
        self.latest
            .as_ref()
            .zip(self.target.as_ref())
            .is_some_and(|(latest, target)| syntax.compare(latest, target).is_gt())
    }

    /// The version comparisons start from. See [`Installed::current`].
    pub fn current_version(&self) -> Option<&Version> {
        self.installed.current(&self.dependency.version_spec)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(severity: UpdateSeverity) -> DependencyCheck {
        let target = Version::new(7, 0, 0);
        DependencyCheck {
            dependency: Dependency {
                name: "dirs".to_string(),
                version_spec: VersionSpec::Caret(Version::new(6, 0, 0)),
                source_file: PathBuf::from("Cargo.toml"),
                line_number: Some(1),
                location: crate::manifest::test_location(RequirementSyntax::Cargo),
                original_line: "dirs = \"6.0.0\"".to_string(),
                manifest_key: None,
                source: crate::types::Source::CratesIo,
                section: Some("dependencies".to_string()),
            },
            installed: Installed::Locked(Version::new(6, 0, 0)),
            in_range: None,
            latest: Some(target.clone()),
            target: Some(target.clone()),
            target_spec: VersionSpec::Caret(target.clone()).rewrite(
                &target,
                UpdateMode::Patch,
                RequirementSyntax::Cargo,
            ),
            severity: Some(severity),
            force_spec: VersionSpec::Caret(target.clone()).rewrite(
                &target,
                UpdateMode::Latest,
                RequirementSyntax::Cargo,
            ),
            installed_withdrawal: None,
            installed_released_at: None,
            target_released_at: None,
            latest_released_at: None,
            check_failed: false,
        }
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
            let mut row = check(UpdateSeverity::Minor);
            let target = Version::new(4, 19, 0);
            let pinned = VersionSpec::Pinned(Version::new(4, 18, 2));
            row.dependency.source = source;
            row.dependency.location = crate::manifest::test_location(syntax);
            row.target = Some(target.clone());
            row.target_spec = pinned.rewrite(&target, UpdateMode::Patch, syntax);
            row.force_spec = pinned.rewrite(&target, UpdateMode::Latest, syntax);
            row.dependency.version_spec = pinned;

            let json = serde_json::to_value(&row).expect("a check serializes");
            assert_eq!(json["dependency"]["spec"], spec);
            assert_eq!(json["target_spec"], target_spec);
            assert_eq!(json["force_spec"], target_spec);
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
    fn a_replacement_for_another_target_is_not_writable() {
        let mut check = check(UpdateSeverity::Patch);
        check.target = Some(Version::new(7, 0, 1));
        assert!(!check.will_update(UpdateMode::Patch));
        assert_eq!(
            check.update_blocker(),
            Some(UpdateBlocker::NoWritableTarget)
        );
        assert!(check.will_update(UpdateMode::Latest));
    }

    #[test]
    fn major_update_is_skipped_unless_forced() {
        let major = check(UpdateSeverity::Major);
        assert!(!major.will_update(UpdateMode::Patch));
        assert!(!major.will_update(UpdateMode::Minor));
        assert!(major.will_update(UpdateMode::Latest));
    }

    #[test]
    fn minor_update_needs_include_minor() {
        let minor = check(UpdateSeverity::Minor);
        assert!(!minor.will_update(UpdateMode::Patch));
        assert!(minor.will_update(UpdateMode::Minor));
    }

    #[test]
    fn patch_update_always_applies() {
        let patch = check(UpdateSeverity::Patch);
        assert!(patch.will_update(UpdateMode::Patch));
    }

    /// The distinction the whole entry is about: a major update is withheld by
    /// policy and `-uf` writes it, so it is not blocked; an unmodellable spec
    /// survives `-uf`, so it is.
    #[test]
    fn severity_filtering_is_not_a_blocker() {
        let major = check(UpdateSeverity::Major);
        assert!(!major.will_update(UpdateMode::Patch));
        assert_eq!(major.update_blocker(), None);
        assert!(major.is_actionable());
    }

    #[test]
    fn complex_spec_is_blocked_as_unmodellable() {
        let mut complex = check(UpdateSeverity::Major);
        complex.dependency.version_spec = VersionSpec::Complex("1.2.3 - 2.3.4".to_string());
        complex.target_spec = None;
        complex.force_spec = None;

        assert!(complex.has_update(), "the row still shows a target");
        assert!(
            !complex.will_update(UpdateMode::Latest),
            "and -uf will not write it"
        );
        assert_eq!(
            complex.update_blocker(),
            Some(UpdateBlocker::UnmodellableSpec)
        );
    }

    #[test]
    fn unconstrained_spec_is_its_own_reason() {
        let mut any = check(UpdateSeverity::Patch);
        any.dependency.version_spec = VersionSpec::Any;
        any.target_spec = None;
        any.force_spec = None;

        assert_eq!(any.update_blocker(), Some(UpdateBlocker::UnconstrainedSpec));
    }

    /// A modellable spec that produced no writable target is still a dead end,
    /// and must not be reported as an unmodellable one.
    #[test]
    fn missing_target_spec_is_reported_separately() {
        let mut check = check(UpdateSeverity::Patch);
        check.target_spec = None;
        check.force_spec = None;

        assert_eq!(
            check.update_blocker(),
            Some(UpdateBlocker::NoWritableTarget)
        );
    }

    #[test]
    fn up_to_date_row_is_never_blocked() {
        let mut none = check(UpdateSeverity::Patch);
        none.target = None;
        none.target_spec = None;
        none.force_spec = None;

        assert!(!none.has_update());
        assert_eq!(none.update_blocker(), None);
    }

    /// The serialized shape - `updatable` plus an optional `blocked_reason` -
    /// is what a `--json` consumer reads, and it is asserted in the CLI crates
    /// rather than here: `core` has no `serde_json` dev-dependency, and adding
    /// one is a `Cargo.toml` change. The invariants the manual `Serialize` impl
    /// depends on are pinned here, including distinct update blocker messages.
    #[test]
    fn blocker_reasons_are_distinguishable() {
        let all = [
            UpdateBlocker::UnmodellableSpec,
            UpdateBlocker::UnconstrainedSpec,
            UpdateBlocker::NoWritableTarget,
            UpdateBlocker::UnknownInstalled,
            UpdateBlocker::Unlocatable,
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
        let dependency = check(UpdateSeverity::Patch).dependency;
        let installed = Version::new(6, 0, 0);
        let failed = DependencyCheck::unchecked(&dependency, Installed::Locked(installed.clone()));

        assert!(failed.check_failed);
        assert!(!failed.has_update());
        assert!(!failed.will_update(UpdateMode::Latest));
        assert_eq!(failed.update_blocker(), None, "not a blocked update");
        assert!(!failed.has_newer_available());
        assert_eq!(failed.reported_latest(), None, "no registry answer to give");
        assert_eq!(
            failed.current_version(),
            Some(&installed),
            "what we did know survives"
        );
    }

    /// The placeholder never escapes as a version anyone could act on, even
    /// when there is nothing installed to fall back to.
    #[test]
    fn a_failed_check_reports_no_latest_without_an_installed_version() {
        let mut dependency = check(UpdateSeverity::Patch).dependency;
        dependency.version_spec = VersionSpec::Any;

        let failed = DependencyCheck::unchecked(&dependency, Installed::without_lock(Ok(())));
        assert_eq!(failed.reported_latest(), None);
        assert_eq!(failed.current_version(), None);
    }

    /// An upper bound is not a current version. `<3.0.0` used to report 3.0.0
    /// as current when nothing was locked, so a registry latest of 2.0.0 looked
    /// like a downgrade and the row showed no update.
    #[test]
    fn an_upper_bound_is_never_the_current_version() {
        let mut row = check(UpdateSeverity::Patch);
        row.installed = Installed::without_lock(Ok(()));
        for spec in [
            VersionSpec::LessThan(Version::new(3, 0, 0)),
            VersionSpec::Maximum(Version::new(3, 0, 0)),
            VersionSpec::NotEqual(Version::new(3, 0, 0)),
        ] {
            row.dependency.version_spec = spec;
            assert_eq!(row.current_version(), None);
        }
    }

    /// Unknown resolution has no current version even when the declaration
    /// names a floor: an unmodelled override may have installed below it.
    #[test]
    fn unknown_resolution_has_no_current_version() {
        let mut row = check(UpdateSeverity::Patch);
        row.installed = Installed::Unknown(crate::installed::UnknownReason::ConsumerMissing(
            "no importer".to_string(),
        ));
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

    #[test]
    fn unrewritable_spec_never_updates() {
        let mut major = check(UpdateSeverity::Major);
        major.force_spec = major.latest.as_ref().and_then(|latest| {
            VersionSpec::Any.rewrite(latest, UpdateMode::Latest, RequirementSyntax::Cargo)
        });
        assert!(!major.will_update(UpdateMode::Latest));
    }
}
