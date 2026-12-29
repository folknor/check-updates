use anyhow::{Context, Result, bail};
use check_updates_core::global::{CommandLine, UpgradeCommand, Verdict};
use check_updates_core::version::RequirementSyntax;
use check_updates_core::{PackageInfo, Version};
use serde::Serialize;
use std::io::ErrorKind;
use std::process::{Command, Output};
use std::str::FromStr;

/// Source of a globally installed package
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum Origin {
    Npm,
    NonPublicRegistry,
    UnverifiedTarball,
}

impl Origin {
    fn from_resolved(name: &str, version: Option<&str>, resolved: Option<&str>) -> Self {
        // Older npm listings can omit resolved. Preserve the npm-list policy
        // for those entries: today's configuration cannot identify the
        // historical source of an installed package.
        let Some(resolved) = resolved.filter(|value| !value.is_empty()) else {
            return Self::Npm;
        };
        // npm lists aliases under their install name. Comparing that name
        // to the registry would check a different package even on npmjs.org.
        if !url::Url::parse(resolved).is_ok_and(|url| crate::npm::is_public_registry_host(&url)) {
            return Self::NonPublicRegistry;
        }
        match crate::installed::check_registry_tarball(resolved, name) {
            Ok(Some(release)) if Some(release.as_str()) == version => Self::Npm,
            _ => Self::UnverifiedTarball,
        }
    }
}

impl std::fmt::Display for Origin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Origin::Npm => write!(f, "npm"),
            Origin::UnverifiedTarball => write!(f, "unverified npm tarball"),
            Origin::NonPublicRegistry => write!(f, "outside the public npm registry"),
        }
    }
}

/// A globally installed package
#[derive(Debug, Clone, Serialize)]
pub struct GlobalPackage {
    pub name: String,
    pub installed_version: Option<Version>,
    #[serde(flatten)]
    pub origin: Origin,
}

impl GlobalPackage {
    pub fn should_query_registry(&self) -> bool {
        self.origin == Origin::Npm && self.installed_version.is_some()
    }

    pub fn registry_verdict(&self, info: Option<&PackageInfo>, same_major: bool) -> Verdict {
        match self.origin {
            Origin::Npm => Verdict::registry_with_syntax(
                self.installed_version.as_ref(),
                info,
                same_major,
                RequirementSyntax::Npm,
            ),
            Origin::UnverifiedTarball => Verdict::NotChecked {
                reason: "npm tarball does not identify the listed package and version",
            },
            Origin::NonPublicRegistry => Verdict::NotChecked {
                reason: "installed from outside the public npm registry",
            },
        }
    }
}

pub type GlobalCheck = check_updates_core::global::GlobalCheck<GlobalPackage>;

/// Discovers globally installed packages
#[derive(Default)]
pub struct GlobalPackageDiscovery;

impl GlobalPackageDiscovery {
    pub fn new() -> Self {
        Self
    }

    /// Discover all globally installed packages
    pub fn discover(&self) -> Vec<GlobalPackage> {
        match self.try_discover() {
            Ok(packages) => packages,
            Err(error) => {
                eprintln!("Global npm discovery failed: {error:#}");
                Vec::new()
            }
        }
    }

    /// Discover npm packages, returning failures to the caller.
    /// An absent npm executable yields an empty list.
    pub fn try_discover(&self) -> Result<Vec<GlobalPackage>> {
        let output = Command::new("npm")
            .args(["list", "-g", "--json", "--depth=0"])
            .output();

        match output {
            Ok(output) => self.read_npm_output(&output),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error).context("could not run npm list"),
        }
    }

    fn read_npm_output(&self, output: &Output) -> Result<Vec<GlobalPackage>> {
        let packages = self.parse_npm_global_json(&String::from_utf8_lossy(&output.stdout));
        if output.status.success() {
            return packages.context("could not read npm list JSON");
        }

        let stderr = String::from_utf8_lossy(&output.stderr);
        let diagnostic = format!("npm list exited with {}\n{}", output.status, stderr.trim());
        let packages = packages.with_context(|| diagnostic.trim_end().to_owned())?;
        if packages.is_empty() {
            bail!("{}", diagnostic.trim_end());
        }

        // npm can emit the installed tree before returning ELSPROBLEMS.
        eprintln!("Warning: {}", diagnostic.trim_end());
        Ok(packages)
    }

    /// Parse `npm list -g --json --depth=0` output
    /// Format: {"dependencies": {"pkg": {"version": "X.Y.Z"}, ...}}
    fn parse_npm_global_json(&self, json_str: &str) -> Result<Vec<GlobalPackage>> {
        let data: serde_json::Value = serde_json::from_str(json_str)?;
        if !data.is_object() {
            bail!("expected an npm listing object");
        }
        let mut packages = Vec::new();

        if let Some(deps) = data.get("dependencies") {
            let deps = deps
                .as_object()
                .context("expected an npm dependencies object")?;
            for (name, dep_data) in deps {
                // The dependency key identifies the install even without a usable version.
                let version = dep_data.get("version").and_then(serde_json::Value::as_str);
                let installed_version = version.and_then(|version| Version::from_str(version).ok());
                // npm's global listing can omit resolved for both registry
                // installs and local tarballs. Keep checking entries without
                // provenance for compatibility with ordinary registry installs.
                let resolved = dep_data.get("resolved").and_then(serde_json::Value::as_str);
                packages.push(GlobalPackage {
                    name: name.clone(),
                    installed_version,
                    origin: Origin::from_resolved(name, version, resolved),
                });
            }
        } else if let Some(error) = data.get("error") {
            bail!("npm returned an error: {error}");
        }

        Ok(packages)
    }
}

/// Generate upgrade commands for outdated global packages
pub fn generate_upgrade_commands(checks: &[GlobalCheck]) -> Vec<UpgradeCommand> {
    let packages: Vec<_> = checks
        .iter()
        .filter_map(|check| match (&check.package.origin, &check.verdict) {
            (Origin::Npm, Verdict::Outdated { target, .. }) => {
                Some(format!("{}@{target}", check.package.name))
            }
            _ => None,
        })
        .collect();
    if packages.is_empty() {
        return Vec::new();
    }
    let args = ["install", "-g", "--"]
        .into_iter()
        .map(String::from)
        .chain(packages);
    vec![UpgradeCommand::Command(CommandLine::new("npm", args))]
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_npm_global_json() {
        let discovery = GlobalPackageDiscovery::new();
        let json = r#"{
            "version": "10.2.0",
            "name": "lib",
            "dependencies": {
                "typescript": {
                    "version": "5.4.5"
                },
                "prettier": {
                    "version": "3.2.5"
                },
                "@angular/cli": {
                    "version": "17.3.8"
                }
            }
        }"#;
        let packages = discovery.parse_npm_global_json(json).expect("should parse");
        assert_eq!(packages.len(), 3);

        let ts = packages
            .iter()
            .find(|p| p.name == "typescript")
            .expect("should find typescript");
        assert_eq!(ts.installed_version.as_ref().unwrap().to_string(), "5.4.5");
        assert_eq!(ts.origin, Origin::Npm);

        let angular = packages
            .iter()
            .find(|p| p.name == "@angular/cli")
            .expect("should find @angular/cli");
        assert_eq!(
            angular.installed_version.as_ref().unwrap().to_string(),
            "17.3.8"
        );
    }

    #[test]
    fn test_parse_npm_global_json_empty() {
        let discovery = GlobalPackageDiscovery::new();
        let json = r#"{"version": "10.2.0", "name": "lib"}"#;
        let packages = discovery.parse_npm_global_json(json).expect("should parse");
        assert!(packages.is_empty());
    }

    #[test]
    fn global_tarballs_must_identify_the_install_name_and_release() {
        let packages = GlobalPackageDiscovery::new()
            .parse_npm_global_json(
                r#"{"dependencies":{
                    "alias":{"version":"1.0.0","resolved":"https://registry.npmjs.org/pkg/-/pkg-1.0.0.tgz"},
                    "pkg":{"version":"1.0.0","resolved":"https://registry.npmjs.org/pkg/-/pkg-2.0.0.tgz"},
                    "other":{"version":"1.0.0","resolved":"https://registry.npmjs.org/other.tgz"},
                    "@org/pkg":{"version":"1.0.0","resolved":"https://registry.npmjs.org/@org/pkg/-/pkg-1.0.0.tgz"}
                }}"#,
            )
            .expect("valid npm listing");
        assert_eq!(packages.len(), 4);
        for package in packages {
            if package.name == "@org/pkg" {
                assert!(package.should_query_registry());
            } else {
                assert_eq!(package.origin, Origin::UnverifiedTarball);
                assert!(!package.should_query_registry());
                assert!(matches!(
                    package.registry_verdict(None, false),
                    Verdict::NotChecked { .. }
                ));
            }
        }
    }

    #[test]
    fn global_sources_outside_the_public_registry_are_not_checked() {
        let discovery = GlobalPackageDiscovery::new();
        let packages = discovery
            .parse_npm_global_json(
                r#"{"dependencies":{
                    "git":{"version":"1.0.0","resolved":"git+ssh://git@example.org/repo.git"},
                    "linked":{"version":"1.0.0","resolved":"file:../../../linked"},
                    "tarball":{"version":"1.0.0","resolved":"https://example.org/pkg.tgz"},
                    "public":{"version":"1.0.0","resolved":"https://registry.npmjs.org/public/-/public-1.0.0.tgz"},
                    "unrecorded":{"version":"1.0.0"}
                }}"#,
            )
            .unwrap();
        assert_eq!(packages.len(), 5);
        for package in packages {
            assert!(package.installed_version.is_some());
            if matches!(package.name.as_str(), "public" | "unrecorded") {
                assert_eq!(package.origin, Origin::Npm);
                assert!(package.should_query_registry());
            } else {
                assert_eq!(package.origin, Origin::NonPublicRegistry);
                assert!(!package.should_query_registry());
                assert!(matches!(
                    package.registry_verdict(None, false),
                    Verdict::NotChecked {
                        reason: "installed from outside the public npm registry",
                    }
                ));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn failed_npm_list_keeps_packages_and_reports_unusable_output() {
        use std::os::unix::process::ExitStatusExt;
        use std::process::ExitStatus;

        let discovery = GlobalPackageDiscovery::new();
        let mut output = Output {
            status: ExitStatus::from_raw(1 << 8),
            stdout: br#"{"dependencies":{"example":{"version":"1.2.3"}},"error":{"code":"ELSPROBLEMS"}}"#
                .to_vec(),
            stderr: b"npm error code ELSPROBLEMS\n".to_vec(),
        };
        let packages = discovery.read_npm_output(&output).unwrap();
        assert_eq!(packages.len(), 1);
        assert_eq!(packages[0].name, "example");

        output.stdout = br#"{"name":"lib"}"#.to_vec();
        let error = discovery.read_npm_output(&output).unwrap_err();
        assert!(error.to_string().contains("ELSPROBLEMS"));

        output.status = ExitStatus::from_raw(0);
        output.stdout = b"invalid JSON".to_vec();
        let error = discovery.read_npm_output(&output).unwrap_err();
        assert_eq!(error.to_string(), "could not read npm list JSON");
    }

    #[test]
    fn unreadable_versions_keep_the_install() {
        let discovery = GlobalPackageDiscovery::new();
        let packages = discovery
            .parse_npm_global_json(r#"{"dependencies":{"broken":{"version":"?"},"missing":{}}}"#)
            .unwrap();

        assert_eq!(packages.len(), 2);
        assert!(
            packages
                .iter()
                .all(|package| package.installed_version.is_none())
        );
    }

    #[test]
    fn test_global_source_display() {
        assert_eq!(Origin::Npm.to_string(), "npm");
    }

    fn test_verdict(installed: &str, latest: &str) -> Verdict {
        let installed = installed.parse().unwrap();
        let latest = latest.parse().unwrap();
        Verdict::compare(&installed, &latest, &latest)
    }

    #[test]
    fn test_generate_upgrade_commands() {
        let target = "5.6.3".parse().expect("valid target");
        let latest = "6.0.0".parse().expect("valid latest");
        let installed: Version = "5.4.5".parse().expect("valid installed version");
        let checks = vec![
            GlobalCheck {
                package: GlobalPackage {
                    name: "@example/package".to_string(),
                    installed_version: Some(installed.clone()),
                    origin: Origin::Npm,
                },
                verdict: Verdict::compare(&installed, &target, &latest),
            },
            GlobalCheck {
                package: GlobalPackage {
                    name: "prettier".to_string(),
                    installed_version: Some(Version::from_str("3.2.5").expect("valid version")),
                    origin: Origin::Npm,
                },
                verdict: test_verdict("3.2.5", "3.2.5"),
            },
            GlobalCheck {
                package: GlobalPackage {
                    name: "eslint".to_string(),
                    installed_version: Some(Version::from_str("9.0.0").expect("valid version")),
                    origin: Origin::Npm,
                },
                verdict: Verdict::unknown("registry lookup failed"),
            },
        ];

        let commands = generate_upgrade_commands(&checks);
        assert_eq!(commands.len(), 1);
        assert_eq!(
            commands[0].to_string(),
            "npm install -g -- @example/package@5.6.3"
        );
    }

    #[test]
    fn test_generate_upgrade_commands_none_outdated() {
        let checks = vec![GlobalCheck {
            package: GlobalPackage {
                name: "typescript".to_string(),
                installed_version: Some(Version::from_str("5.6.3").expect("valid version")),
                origin: Origin::Npm,
            },
            verdict: test_verdict("5.6.3", "5.6.3"),
        }];

        let commands = generate_upgrade_commands(&checks);
        assert!(commands.is_empty());
    }
}
