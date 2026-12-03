use anyhow::Result;
use check_updates_core::Version;
use serde::Serialize;
use std::process::Command;
use std::str::FromStr;

/// Source of a globally installed package
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum Origin {
    Npm,
}

impl std::fmt::Display for Origin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Origin::Npm => write!(f, "npm"),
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
        self.discover_npm_packages().unwrap_or_default()
    }

    /// Discover npm global packages using `npm list -g --json --depth=0`
    fn discover_npm_packages(&self) -> Result<Vec<GlobalPackage>> {
        let output = Command::new("npm")
            .args(["list", "-g", "--json", "--depth=0"])
            .output();

        match output {
            Ok(output) if output.status.success() => {
                self.parse_npm_global_json(&String::from_utf8_lossy(&output.stdout))
            }
            _ => Ok(Vec::new()),
        }
    }

    /// Parse `npm list -g --json --depth=0` output
    /// Format: {"dependencies": {"pkg": {"version": "X.Y.Z"}, ...}}
    fn parse_npm_global_json(&self, json_str: &str) -> Result<Vec<GlobalPackage>> {
        let data: serde_json::Value = serde_json::from_str(json_str)?;
        let mut packages = Vec::new();

        if let Some(deps) = data.get("dependencies").and_then(|v| v.as_object()) {
            for (name, dep_data) in deps {
                let installed_version = dep_data
                    .get("version")
                    .and_then(serde_json::Value::as_str)
                    .and_then(|version| Version::from_str(version).ok());
                packages.push(GlobalPackage {
                    name: name.clone(),
                    installed_version,
                    origin: Origin::Npm,
                });
            }
        }

        Ok(packages)
    }
}

/// Generate upgrade commands for outdated global packages
pub fn generate_upgrade_commands(checks: &[GlobalCheck]) -> Vec<String> {
    let outdated: Vec<&GlobalCheck> = checks.iter().filter(|c| c.verdict.can_upgrade()).collect();

    if outdated.is_empty() {
        return Vec::new();
    }

    let package_names: Vec<&str> = outdated.iter().map(|c| c.package.name.as_str()).collect();
    vec![format!("npm install -g {}", package_names.join(" "))]
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use check_updates_core::global::Verdict;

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
        let checks = vec![
            GlobalCheck {
                package: GlobalPackage {
                    name: "typescript".to_string(),
                    installed_version: Some(Version::from_str("5.4.5").expect("valid version")),
                    origin: Origin::Npm,
                },
                verdict: test_verdict("5.4.5", "5.6.3"),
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
        assert_eq!(commands[0], "npm install -g typescript");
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
