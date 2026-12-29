use crate::fetch::PrereleasePolicy;
use crate::types::{
    Candidate, Comparison, Dependency, DependencyCheck, Installed, Lookup, PackageInfo, UpdateMode,
    UpdateSeverity,
};
use crate::version::{RequirementSyntax, Version, VersionSpec};

/// Resolves dependencies and determines what updates are available
pub struct DependencyResolver;

impl DependencyResolver {
    pub fn new() -> Self {
        Self
    }

    /// Resolve a single dependency
    pub fn resolve(
        &self,
        dependency: &Dependency,
        package_info: &PackageInfo,
        installed: &Installed,
        syntax: RequirementSyntax,
    ) -> DependencyCheck {
        let spec = &dependency.version_spec;
        let upper = match spec {
            VersionSpec::Range { max, .. } => Some(max),
            _ => None,
        };
        let policy = PrereleasePolicy::new(installed.version(), spec.base_version(), upper);
        let latest = package_info.latest(&policy);

        let in_range = self.calculate_in_range(
            spec,
            package_info.candidates(&policy),
            installed.version(),
            syntax,
        );
        let current = installed.current(spec);
        let is_newer =
            |candidate: &Version, current: &Version| syntax.compare(candidate, current).is_gt();
        let target = match current {
            Some(current) => in_range
                .as_ref()
                .filter(|version| is_newer(version, current))
                .or_else(|| latest.filter(|version| is_newer(version, current)))
                .cloned(),
            None if matches!(installed, Installed::Declared(_)) => {
                in_range.clone().or_else(|| latest.cloned())
            }
            None => latest.cloned(),
        };
        let writable_current = current.filter(|_| dependency.declaration_blocker().is_none());
        let lookup_date = |version: &Version| package_info.published_at(version).map(str::to_owned);
        // A replacement counts only if this declaration's location accepts
        // it, so a reported spec and a planned write cannot disagree.
        let accepted = |spec: crate::version::WritableSpec| {
            dependency
                .location
                .as_ref()
                .is_none_or(|location| location.replacement(&spec).is_ok())
                .then_some(spec)
        };
        let candidate = |version: &Version, mode: UpdateMode| Candidate {
            severity: Self::calculate_severity_with_syntax(current, Some(version), syntax),
            released_at: lookup_date(version),
            spec: writable_current
                .filter(|current| is_newer(version, current))
                .and_then(|_| spec.rewrite(version, mode, syntax))
                .filter(|rewritten| rewritten.targets(version))
                .and_then(accepted),
            version: version.clone(),
        };

        let preferred = target
            .as_ref()
            .map(|target| candidate(target, UpdateMode::Patch));
        // `latest` is at least the preferred version whenever one exists, so
        // forcing never displays or writes a downgrade.
        let forced = preferred
            .as_ref()
            .and(latest)
            .map(|latest| candidate(latest, UpdateMode::Latest));

        DependencyCheck {
            dependency: dependency.clone(),
            installed: installed.clone(),
            lookup: Lookup::Answered(Box::new(Comparison {
                in_range,
                latest: latest.cloned(),
                latest_released_at: latest.and_then(lookup_date),
                installed_released_at: installed.version().and_then(lookup_date),
                withdrawal: installed.version().and_then(|v| package_info.withdrawal(v)),
                preferred,
                forced,
            })),
        }
    }

    /// Classify the move from `current` to `target`.
    ///
    /// `None` means "this is not an update", and nothing else. It used to also
    /// mean "this is an update we have no field to name it by": the three
    /// fields were compared independently, so `1.2.0-rc1` -> `1.2.0` had major,
    /// minor and patch all equal and fell through to `None`. That row had a
    /// real target, printed a blank severity column, and the write policy
    /// refused to write it in every non-force mode - a real available update, displayed
    /// blank. The same hole swallowed `1.2.0` -> `1.2.0.post1`, `1.2.3` ->
    /// `1.2.3.4` and every local-segment move.
    ///
    /// So the ordering decides whether there is an update at all - one
    /// comparison, using the same `Ord` the rest of the pipeline uses - and the
    /// fields only choose the *name*. Anything that is newer without changing
    /// the triple (leaving a pre-release, gaining a post-release, a fourth
    /// release segment, a local segment) is a `Patch`: it is the smallest class
    /// we have, and classing it lower than it deserves would hide it, while
    /// classing it higher would only mean `-u` declines to write a de-risking
    /// move.
    ///
    /// An epoch bump is a `Major`. PEP 440 epochs exist precisely to restart a
    /// version series, so `1.0` -> `1!0.1` is the most disruptive move there is
    /// even though the release tuple went down.
    pub fn calculate_severity(
        current: Option<&Version>,
        target: Option<&Version>,
    ) -> Option<UpdateSeverity> {
        Self::severity_by(current, target, Version::cmp)
    }

    pub fn calculate_severity_with_syntax(
        current: Option<&Version>,
        target: Option<&Version>,
        syntax: RequirementSyntax,
    ) -> Option<UpdateSeverity> {
        Self::severity_by(current, target, |left, right| syntax.compare(left, right))
    }

    fn severity_by(
        current: Option<&Version>,
        target: Option<&Version>,
        compare: impl Fn(&Version, &Version) -> std::cmp::Ordering,
    ) -> Option<UpdateSeverity> {
        let current = current?;
        let target = target?;

        if !compare(target, current).is_gt() {
            return None;
        }

        if target.epoch != current.epoch || target.major > current.major {
            Some(UpdateSeverity::Major)
        } else if target.minor > current.minor {
            Some(UpdateSeverity::Minor)
        } else {
            Some(UpdateSeverity::Patch)
        }
    }

    /// The latest version this dependency can move to while staying within the
    /// spirit of its declared constraint.
    ///
    /// For every bounded spec that is exactly "the maximum version the spec
    /// accepts", so the answer comes straight from
    /// [`VersionSpec::satisfies_with_syntax`], read in the manifest's own
    /// ecosystem (npm `18` is a release prefix, Cargo `^0` spans `0.x`).
    ///
    /// `Minimum` and `GreaterThan` need an extra rule, and it is deliberate.
    /// An unbounded spec is satisfied by every version ever published, so
    /// "the maximum satisfying version" degenerates to "the latest version" and
    /// the answer carries no information at all - `in_range` would simply
    /// duplicate `latest`, and [`crate::plan::Row::has_newer_available`] would be
    /// permanently false, suppressing the "(x.y.z available)" hint precisely
    /// when there is something to hint at.
    ///
    /// So for those two variants "in range" means the newest release in the
    /// major series the dependency is actually on - the floor series, raised to the
    /// installed major when the lock file has moved past the declared floor.
    /// A `>=2.28.0` dependency installed at 2.28.0 with 2.32.3 and 3.1.0
    /// published is offered 2.32.3, and told 3.1.0 exists.
    ///
    /// This is not a contradiction of `satisfies`. `satisfies` answers "may this
    /// version be used?", which 3.1.0 may; this answers "where should we move
    /// to?", which is a different question and the only one with a useful answer
    /// for an unbounded floor. Crossing a major boundary stays available through
    /// `--force`, where it is an explicit choice rather than a silent one.
    fn calculate_in_range<'a>(
        &self,
        spec: &VersionSpec,
        available_versions: impl Iterator<Item = &'a Version>,
        installed: Option<&Version>,
        syntax: RequirementSyntax,
    ) -> Option<Version> {
        available_versions
            .filter(|v| {
                if !spec.satisfies_with_syntax(v, syntax) {
                    return false;
                }

                match spec {
                    VersionSpec::Minimum(base) | VersionSpec::GreaterThan(base) => {
                        let series = match installed {
                            Some(inst) => base.major_series().max(inst.major_series()),
                            None => base.major_series(),
                        };
                        v.major_series() == series
                    }
                    _ => true,
                }
            })
            .max_by(|left, right| syntax.compare(left, right))
            .cloned()
    }
}

impl Default for DependencyResolver {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::fetch::{Registry, Release, Withdrawal, package_info};
    use crate::plan::View;
    use crate::types::UpdateBlocker;
    use crate::version::WritableSpec;
    use std::path::PathBuf;
    use std::str::FromStr;

    /// Reads a resolved check the way the report and the writer do.
    trait Probe {
        fn in_range(&self) -> Option<Version>;
        fn target(&self) -> Option<Version>;
        fn severity(&self) -> Option<UpdateSeverity>;
        fn target_spec(&self) -> Option<&WritableSpec>;
        fn force_spec(&self) -> Option<&WritableSpec>;
        fn will_update(&self, mode: UpdateMode) -> bool;
        fn update_blocker(&self) -> Option<UpdateBlocker>;
        fn has_newer_available(&self) -> bool;
        fn has_update(&self) -> bool;
    }

    impl Probe for DependencyCheck {
        fn in_range(&self) -> Option<Version> {
            self.comparison()?.in_range().cloned()
        }
        fn target(&self) -> Option<Version> {
            self.row(View::Report).target().cloned()
        }
        fn severity(&self) -> Option<UpdateSeverity> {
            self.row(View::Report).severity()
        }
        fn target_spec(&self) -> Option<&WritableSpec> {
            self.comparison()?.preferred()?.spec()
        }
        fn force_spec(&self) -> Option<&WritableSpec> {
            self.comparison()?.forced()?.spec()
        }
        fn will_update(&self, mode: UpdateMode) -> bool {
            self.selected(mode).is_some()
        }
        fn update_blocker(&self) -> Option<UpdateBlocker> {
            self.row(View::Report).blocker()
        }
        fn has_newer_available(&self) -> bool {
            self.row(View::Report).has_newer_available()
        }
        fn has_update(&self) -> bool {
            self.row(View::Report).target().is_some()
        }
    }

    fn create_test_dependency(name: &str, spec_str: &str) -> Dependency {
        Dependency {
            name: name.to_string(),
            version_spec: VersionSpec::parse(spec_str).unwrap(),
            source_file: PathBuf::from("test.txt"),
            line_number: Some(1),
            location: crate::manifest::test_location(RequirementSyntax::Python),
            original_line: format!("{name}=={spec_str}"),
            manifest_key: None,
            source: crate::types::Source::PyPi,
            section: None,
        }
    }

    fn create_package_info(name: &str, versions: &[&str]) -> PackageInfo {
        package_info(
            Registry::PyPi,
            name,
            versions.iter().map(|version| Release {
                version,
                published_at: None,
                withdrawal: None,
            }),
            true,
        )
        .unwrap()
    }

    #[test]
    fn python_wildcard_exclusion_guides_the_target_without_rewriting() {
        let dep = create_test_dependency("demo", "!=1!1.2.*");
        let installed = Installed::Locked("1.2.1".parse().unwrap());
        let info = create_package_info("demo", &["1.2.1", "1.2.2", "1!1.2.3"]);

        let check =
            DependencyResolver::new().resolve(&dep, &info, &installed, RequirementSyntax::Python);

        let allowed = Some("1.2.2".parse().unwrap());
        assert_eq!(check.in_range(), allowed);
        assert_eq!(check.target(), allowed);
        assert_eq!(check.latest().cloned(), Some("1!1.2.3".parse().unwrap()));
        assert!(check.target_spec().is_none());
        assert!(check.force_spec().is_none());
    }

    #[test]
    fn installed_prerelease_checks_its_own_release_series_without_the_flag() {
        let dep = create_test_dependency("demo", "^2.0.0-rc.1");
        let installed = Installed::Locked("2.0.0-rc.1".parse().unwrap());
        for stable in [None, Some("1.9.0")] {
            let info = package_info(
                Registry::Npm,
                "demo",
                ["3.0.0-rc.1", "2.0.0-rc.5", "2.0.0-rc.1"]
                    .into_iter()
                    .chain(stable)
                    .map(|version| Release {
                        version,
                        published_at: None,
                        withdrawal: None,
                    }),
                false,
            )
            .unwrap();
            let check =
                DependencyResolver::new().resolve(&dep, &info, &installed, RequirementSyntax::Npm);
            let expected = Some("2.0.0-rc.5".parse().unwrap());
            assert_eq!(check.in_range(), expected);
            assert_eq!(check.target(), expected);
            assert_eq!(check.latest().cloned(), expected);
            assert_eq!(check.severity(), Some(UpdateSeverity::Patch));
        }
    }

    #[test]
    fn a_withdrawn_install_is_reported_even_without_an_eligible_release() {
        let dep = create_test_dependency("demo", "^1.0.0");
        let installed = Installed::Locked("1.0.0+build".parse().unwrap());
        let info = package_info(
            Registry::Sparse,
            "demo",
            [Release {
                version: "1.0.0",
                published_at: Some("2026-01-01T00:00:00Z"),
                withdrawal: Some(Withdrawal::Yanked),
            }],
            true,
        )
        .unwrap();
        let check =
            DependencyResolver::new().resolve(&dep, &info, &installed, RequirementSyntax::Cargo);
        assert!(!check.is_failed());
        assert_eq!(check.withdrawal(), Some(Withdrawal::Yanked));
        assert_eq!(
            check.comparison().unwrap().installed_released_at(),
            Some("2026-01-01T00:00:00Z")
        );
        assert!(check.latest().cloned().is_none());
        assert!(check.target().is_none());
        assert!(!check.will_update(UpdateMode::Latest));
    }

    #[test]
    fn cargo_build_metadata_alone_does_not_trigger_an_update() {
        let mut dep = create_test_dependency("demo", "0.9.34");
        dep.location = crate::manifest::test_location(RequirementSyntax::Cargo);
        let info = create_package_info("demo", &["0.9.34+deprecated"]);
        let locked = Installed::Locked("0.9.34+a".parse().unwrap());
        for installed in [Installed::without_lock(Ok(())), locked] {
            let check = DependencyResolver::new().resolve(
                &dep,
                &info,
                &installed,
                RequirementSyntax::Cargo,
            );
            assert!(check.target().is_none());
            assert!(check.severity().is_none());
            assert!(check.force_spec().is_none());
        }
    }

    #[test]
    fn short_requirements_find_their_in_range_release_per_ecosystem() {
        for (syntax, declared, versions, installed, expected) in [
            (
                RequirementSyntax::Cargo,
                "^0",
                ["0.1.0", "0.5.2", "1.0.0"],
                "0.1.0",
                "0.5.2",
            ),
            (
                RequirementSyntax::Cargo,
                "=1.2",
                ["1.2.0", "1.2.7", "1.3.0"],
                "1.2.0",
                "1.2.7",
            ),
            (
                RequirementSyntax::Npm,
                "18",
                ["18.0.0", "18.3.1", "19.0.0"],
                "18.0.0",
                "18.3.1",
            ),
        ] {
            let mut dep = create_test_dependency("demo", declared);
            dep.location = crate::manifest::test_location(syntax);
            let info = create_package_info("demo", &versions);
            let installed = Installed::Locked(installed.parse().unwrap());
            let check = DependencyResolver::new().resolve(&dep, &info, &installed, syntax);
            assert_eq!(
                check
                    .in_range()
                    .as_ref()
                    .map(ToString::to_string)
                    .as_deref(),
                Some(expected),
                "{declared} under {syntax:?}"
            );
            assert_eq!(check.target(), Some(expected.parse().unwrap()));
        }
    }

    #[test]
    fn python_local_versions_keep_their_order_and_dates() {
        let dep = create_test_dependency("demo", ">=1.0");
        let info = package_info(
            Registry::PyPi,
            "demo",
            [Release {
                version: "1.0.0+cpu",
                published_at: Some("2026-01-01T00:00:00Z"),
                withdrawal: None,
            }],
            false,
        )
        .unwrap();
        let installed = Installed::Locked("1.0+cpu".parse().unwrap());
        let resolver = DependencyResolver::new();
        let check = resolver.resolve(&dep, &info, &installed, RequirementSyntax::Python);
        assert!(check.target().is_none());
        assert_eq!(
            check.comparison().unwrap().installed_released_at(),
            Some("2026-01-01T00:00:00Z")
        );

        let installed = Installed::Locked("1.0".parse().unwrap());
        let check = resolver.resolve(&dep, &info, &installed, RequirementSyntax::Python);
        assert_eq!(check.target(), Some("1.0+cpu".parse().unwrap()));
        assert!(
            check
                .comparison()
                .unwrap()
                .installed_released_at()
                .is_none()
        );
    }

    #[test]
    fn a_minor_target_past_the_cap_requires_force() {
        let resolver = DependencyResolver::new();
        let dep = create_test_dependency("pandas", ">=2.0,<2.2");
        let info = create_package_info("pandas", &["2.1.4", "2.3.0"]);
        let installed = Installed::Locked("2.1.4".parse().unwrap());
        let check = resolver.resolve(&dep, &info, &installed, RequirementSyntax::Python);

        assert_eq!(check.target(), Some("2.3.0".parse().unwrap()));
        assert_eq!(check.severity(), Some(UpdateSeverity::Minor));
        assert!(!check.will_update(UpdateMode::Minor));
        assert!(check.will_update(UpdateMode::Latest));
        assert_eq!(check.update_blocker(), None);
    }

    #[test]
    fn an_excluded_prerelease_has_a_no_writable_target_blocker() {
        let resolver = DependencyResolver::new();
        let dep = create_test_dependency("foo", ">=1.0,<1.5");
        let info = create_package_info("foo", &["1.4.0", "1.5.0rc1"]);
        let installed = Installed::Locked(Version::new(1, 4, 0));
        let check = resolver.resolve(&dep, &info, &installed, RequirementSyntax::Python);

        assert_eq!(check.target(), Some("1.5.0rc1".parse().unwrap()));
        assert!(!check.will_update(UpdateMode::Minor));
        assert!(!check.will_update(UpdateMode::Latest));
        assert_eq!(
            check.update_blocker(),
            Some(crate::types::UpdateBlocker::NoWritableTarget)
        );
    }

    #[test]
    fn test_in_range_update() {
        let resolver = DependencyResolver::new();
        let dep = create_test_dependency("requests", ">=2.28.0,<3.0.0");
        let pkg_info = create_package_info("requests", &["2.28.0", "2.32.3", "3.1.0"]);

        let installed = Version::from_str("2.28.0").unwrap();
        let result = resolver.resolve(
            &dep,
            &pkg_info,
            &Installed::Locked(installed),
            RequirementSyntax::Python,
        );

        // Target should be 2.32.3 (in-range update)
        assert!(result.target().is_some());
        assert_eq!(result.target().as_ref().unwrap().to_string(), "2.32.3");
        assert_eq!(result.severity(), Some(UpdateSeverity::Minor));

        // Should have newer available (3.1.0)
        assert!(result.has_newer_available());
    }

    #[test]
    fn test_force_only_update() {
        let resolver = DependencyResolver::new();
        let dep = create_test_dependency("flask", "^2.0.0");
        let pkg_info = create_package_info("flask", &["2.0.0", "2.3.3", "3.0.0"]);

        // Installed at latest in-range (2.3.3)
        let installed = Version::from_str("2.3.3").unwrap();
        let result = resolver.resolve(
            &dep,
            &pkg_info,
            &Installed::Locked(installed),
            RequirementSyntax::Python,
        );

        // Target should be 3.0.0 (no in-range update, so force)
        assert!(result.target().is_some());
        assert_eq!(result.target().as_ref().unwrap().to_string(), "3.0.0");
        assert_eq!(result.severity(), Some(UpdateSeverity::Major));

        // No newer available (target IS the latest)
        assert!(!result.has_newer_available());
    }

    // A wildcard dependency with no lock entry still has a current version to
    // compare against, so it gets a target, a severity and a rewritable spec
    // instead of silently never updating.
    #[test]
    fn wildcard_without_a_lockfile_still_resolves() {
        let resolver = DependencyResolver::new();
        let dep = create_test_dependency("numpy", "==1.24.*");
        let pkg_info = create_package_info("numpy", &["1.24.0", "1.24.4", "1.26.0"]);

        let result = resolver.resolve(
            &dep,
            &pkg_info,
            &Installed::without_lock(Ok(())),
            RequirementSyntax::Python,
        );

        assert_eq!(result.in_range().as_ref().unwrap().to_string(), "1.24.4");
        assert_eq!(result.target().as_ref().unwrap().to_string(), "1.24.4");
        assert_eq!(result.severity(), Some(UpdateSeverity::Patch));
        assert_eq!(result.target_spec().unwrap().to_string(), "==1.24.*");
        assert!(result.will_update(UpdateMode::Patch));
    }

    // An unbounded floor is satisfied by every version ever published, so
    // "maximum satisfying version" would just be `latest` and the field would
    // carry nothing. "In range" for `>=` therefore means the newest release in
    // the series the dependency is on: the user is offered 2.32.3 and told that
    // 3.1.0 exists, rather than being offered nothing and told nothing.
    #[test]
    fn declared_ceiling_has_no_baseline_for_an_edit() {
        let dep = create_test_dependency("foo", "<3.0");
        let info = create_package_info("foo", &["2.0", "3.1"]);
        let check = DependencyResolver::new().resolve(
            &dep,
            &info,
            &Installed::without_lock(Ok(())),
            RequirementSyntax::Python,
        );
        assert_eq!(check.target(), Some(Version::new(2, 0, 0)));
        assert_eq!(check.update_blocker(), Some(UpdateBlocker::MissingBaseline));
        assert!(!check.will_update(UpdateMode::Latest));
    }

    #[test]
    fn unbounded_minimum_stays_in_its_major_series() {
        let resolver = DependencyResolver::new();
        let dep = create_test_dependency("requests", ">=2.28.0");
        let pkg_info = create_package_info("requests", &["2.28.0", "2.32.3", "3.1.0"]);

        let installed = Version::from_str("2.28.0").unwrap();
        let result = resolver.resolve(
            &dep,
            &pkg_info,
            &Installed::Locked(installed),
            RequirementSyntax::Python,
        );

        assert_eq!(result.in_range().as_ref().unwrap().to_string(), "2.32.3");
        assert_eq!(result.severity(), Some(UpdateSeverity::Minor));
        assert!(result.will_update(UpdateMode::Minor));

        // The major release is still reachable, and still visible.
        assert!(result.has_newer_available());
        assert_eq!(result.latest().unwrap().to_string(), "3.1.0");
        assert_eq!(result.force_spec().unwrap().to_string(), ">=3.1.0");
    }

    // The floor rises with the lock file: a dependency declared `>=1.0.0` but
    // installed at 2.x is on the 2.x series, not the 1.x one its spec names.
    #[test]
    fn installed_major_raises_the_series_above_the_declared_floor() {
        let resolver = DependencyResolver::new();
        let dep = create_test_dependency("serde", ">=1.0.0");
        let pkg_info = create_package_info("serde", &["1.0.9", "2.1.0", "2.4.2", "3.0.0"]);

        let installed = Version::from_str("2.1.0").unwrap();
        let result = resolver.resolve(
            &dep,
            &pkg_info,
            &Installed::Locked(installed),
            RequirementSyntax::Python,
        );

        assert_eq!(result.in_range().as_ref().unwrap().to_string(), "2.4.2");
    }

    // A move that leaves the triple untouched is still an update. Comparing
    // major, minor and patch independently classified it `None`, which printed
    // a blank severity column and stopped `-u` from ever writing it.
    #[test]
    fn updates_that_do_not_change_the_triple_are_still_classified() {
        let sev = |from: &str, to: &str| {
            DependencyResolver::calculate_severity(
                Some(&Version::from_str(from).unwrap()),
                Some(&Version::from_str(to).unwrap()),
            )
        };

        assert_eq!(sev("1.2.0-rc1", "1.2.0"), Some(UpdateSeverity::Patch));
        assert_eq!(sev("1.2.0", "1.2.0.post1"), Some(UpdateSeverity::Patch));
        assert_eq!(sev("1.2.3", "1.2.3.4"), Some(UpdateSeverity::Patch));
        assert_eq!(sev("1.0.0+cpu", "1.0.0+cu118"), Some(UpdateSeverity::Patch));

        assert_eq!(sev("1.2.3", "1.3.0"), Some(UpdateSeverity::Minor));
        assert_eq!(sev("1.2.3", "2.0.0"), Some(UpdateSeverity::Major));
        // An epoch reset is the most disruptive move there is, even though the
        // release tuple went down.
        assert_eq!(sev("2024.1", "1!0.1"), Some(UpdateSeverity::Major));
    }

    // `None` means "not an update" and nothing else. A target that is not newer
    // must not be classified by whichever field happens to be larger.
    #[test]
    fn a_target_that_is_not_newer_has_no_severity() {
        let sev = |from: &str, to: &str| {
            DependencyResolver::calculate_severity(
                Some(&Version::from_str(from).unwrap()),
                Some(&Version::from_str(to).unwrap()),
            )
        };

        assert_eq!(sev("1.2.3", "1.2.3"), None);
        assert_eq!(sev("1.2.3", "1.1.5"), None);
        assert_eq!(sev("1.2.0", "1.2.0-rc1"), None);
        assert_eq!(sev("1.4.0.post1", "1.4.0"), None);
    }

    // The whole point, end to end: a prerelease installed against a released
    // target produces a row that is written, not a blank column.
    #[test]
    fn prerelease_to_release_is_a_writable_update() {
        let resolver = DependencyResolver::new();
        let dep = create_test_dependency("flask", ">=1.2.0-rc1");
        let pkg_info = create_package_info("flask", &["1.2.0-rc1", "1.2.0"]);

        let installed = Version::from_str("1.2.0-rc1").unwrap();
        let result = resolver.resolve(
            &dep,
            &pkg_info,
            &Installed::Locked(installed),
            RequirementSyntax::Python,
        );

        assert_eq!(result.target().as_ref().unwrap().to_string(), "1.2.0");
        assert_eq!(result.severity(), Some(UpdateSeverity::Patch));
        assert!(result.will_update(UpdateMode::Patch));
    }

    // Unknown resolution must never hide a release: with `^3.0.0` declared and
    // an override that may have installed 1.x, the floor 3.0.0 would make the
    // registry latest look current. The row targets latest and is not writable.
    #[test]
    fn unknown_resolution_reports_latest_and_writes_nothing() {
        let resolver = DependencyResolver::new();
        let dep = create_test_dependency("foo", "^3.0.0");
        let pkg_info = create_package_info("foo", &["1.0.0", "3.0.0"]);

        let unknown = Installed::Unknown(crate::installed::UnknownReason::Redirected(
            "override not modelled".to_string(),
        ));
        let result = resolver.resolve(&dep, &pkg_info, &unknown, RequirementSyntax::Python);

        assert_eq!(result.target().as_ref().unwrap().to_string(), "3.0.0");
        assert_eq!(result.severity(), None);
        assert!(!result.will_update(UpdateMode::Latest));
    }

    #[test]
    fn test_no_update_needed() {
        let resolver = DependencyResolver::new();
        let dep = create_test_dependency("flask", ">=2.3.3");
        let pkg_info = create_package_info("flask", &["2.0.0", "2.3.3"]);

        let installed = Version::from_str("2.3.3").unwrap();
        let result = resolver.resolve(
            &dep,
            &pkg_info,
            &Installed::Locked(installed),
            RequirementSyntax::Python,
        );

        // No update needed
        assert!(result.target().is_none());
        assert!(!result.has_update());
    }
}
