use crate::fetch::{PrereleasePolicy, Withdrawal};
use crate::version::RequirementSyntax;
use crate::{DependencyResolver, PackageInfo, UpdateSeverity, Version};
use serde::ser::SerializeStruct;
use serde::{Serialize, Serializer};
use std::fmt;

/// A terminal suggestion for a global install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpgradeCommand {
    Command(CommandLine),
    Comment(String),
}

impl fmt::Display for UpgradeCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Command(command) => fmt::Display::fmt(command, f),
            Self::Comment(message) => write!(f, "# {message}"),
        }
    }
}

/// One or more invocations that run in order, stopping on the first failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandLine {
    first: Invocation,
    following: Vec<Invocation>,
    directory: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Invocation {
    program: String,
    args: Vec<String>,
}

impl CommandLine {
    pub fn new(
        program: impl Into<String>,
        args: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            first: Invocation {
                program: program.into(),
                args: args.into_iter().map(Into::into).collect(),
            },
            following: Vec::new(),
            directory: None,
        }
    }

    #[must_use]
    pub fn then(
        mut self,
        program: impl Into<String>,
        args: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.following.push(Invocation {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
        });
        self
    }

    #[must_use]
    pub fn in_directory(mut self, directory: impl Into<String>) -> Self {
        self.directory = Some(directory.into());
        self
    }
}

impl fmt::Display for CommandLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(directory) = &self.directory {
            f.write_str("(cd -- ")?;
            // An explicit relative path bypasses CDPATH and the special '-' operand.
            if !directory.starts_with('/') {
                f.write_str("./")?;
            }
            write_shell_word(f, directory)?;
            f.write_str(" && ")?;
        }
        for (index, invocation) in std::iter::once(&self.first)
            .chain(&self.following)
            .enumerate()
        {
            if index > 0 {
                f.write_str(" && ")?;
            }
            write_shell_word(f, &invocation.program)?;
            for arg in &invocation.args {
                f.write_str(" ")?;
                write_shell_word(f, arg)?;
            }
        }
        if self.directory.is_some() {
            f.write_str(")")?;
        }
        Ok(())
    }
}

fn write_shell_word(f: &mut fmt::Formatter<'_>, word: &str) -> fmt::Result {
    if !word.is_empty()
        && word
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_@%+,:./-".contains(&byte))
    {
        f.write_str(word)
    } else {
        write!(f, "'{}'", word.replace('\'', "'\\''"))
    }
}

/// One result for a discovered global install.
#[derive(Debug, Clone)]
pub struct GlobalCheck<P> {
    pub package: P,
    pub verdict: Verdict,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Verdict {
    Current {
        #[serde(flatten)]
        comparison: CurrentComparison,
    },
    Outdated {
        target: Version,
        latest: Version,
        severity: UpdateSeverity,
        #[serde(skip_serializing_if = "Option::is_none")]
        installed_withdrawal: Option<Withdrawal>,
    },
    Withdrawn {
        latest: Option<Version>,
        installed_withdrawal: Withdrawal,
    },
    SourceDrift {
        commits_behind: u64,
        latest_hash: Option<String>,
        dirty: bool,
    },
    NotChecked {
        reason: &'static str,
    },
    Unknown {
        #[serde(skip_serializing_if = "Option::is_none")]
        latest: Option<Version>,
        reason: &'static str,
        dirty: Option<bool>,
    },
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum CurrentComparison {
    Registry {
        target: Version,
        #[serde(skip_serializing_if = "Option::is_none")]
        latest: Option<Box<Version>>,
    },
    Source {
        latest_hash: Option<String>,
    },
}

impl Verdict {
    pub fn registry(
        installed: Option<&Version>,
        info: Option<&PackageInfo>,
        same_major: bool,
    ) -> Self {
        let syntax = info.map_or(RequirementSyntax::Python, PackageInfo::syntax);
        Self::registry_with_syntax(installed, info, same_major, syntax)
    }

    /// Compare registry releases using the ecosystem's version precedence.
    pub fn registry_with_syntax(
        installed: Option<&Version>,
        info: Option<&PackageInfo>,
        same_major: bool,
        syntax: RequirementSyntax,
    ) -> Self {
        let Some(installed) = installed else {
            return Self::NotChecked {
                reason: "installed version unavailable",
            };
        };
        let Some(info) = info else {
            return Self::unknown("registry lookup failed");
        };
        let policy = PrereleasePolicy::new(Some(installed), None, None);
        let withdrawal = info.withdrawal(installed);
        let Some(latest) = info.latest(&policy) else {
            return withdrawal.map_or_else(
                || Self::unknown("no eligible release"),
                |installed_withdrawal| Self::Withdrawn {
                    latest: None,
                    installed_withdrawal,
                },
            );
        };
        let target = if same_major {
            let Some(target) = info
                .candidates(&policy)
                .rfind(|version| version.major_series() == installed.major_series())
            else {
                return withdrawal.map_or_else(
                    || Self::Unknown {
                        reason: "no eligible release in the installed major series",
                        latest: Some(latest.clone()),
                        dirty: None,
                    },
                    |installed_withdrawal| Self::Withdrawn {
                        latest: Some(latest.clone()),
                        installed_withdrawal,
                    },
                );
            };
            target
        } else {
            latest
        };
        let severity = DependencyResolver::calculate_severity_with_syntax(
            Some(installed),
            Some(target),
            syntax,
        );
        Self::registry_comparison(target, latest, severity, withdrawal)
    }

    pub fn compare(installed: &Version, target: &Version, latest: &Version) -> Self {
        let severity = DependencyResolver::calculate_severity(Some(installed), Some(target));
        Self::registry_comparison(target, latest, severity, None)
    }

    fn registry_comparison(
        target: &Version,
        latest: &Version,
        severity: Option<UpdateSeverity>,
        withdrawal: Option<Withdrawal>,
    ) -> Self {
        match (severity, withdrawal) {
            (Some(severity), installed_withdrawal) => Self::Outdated {
                target: target.clone(),
                latest: latest.clone(),
                severity,
                installed_withdrawal,
            },
            (None, Some(installed_withdrawal)) => Self::Withdrawn {
                latest: Some(latest.clone()),
                installed_withdrawal,
            },
            (None, None) => Self::Current {
                comparison: CurrentComparison::Registry {
                    latest: (latest.major_series() != target.major_series())
                        .then(|| Box::new(latest.clone())),
                    target: target.clone(),
                },
            },
        }
    }

    pub fn source(commits_behind: u64, latest_hash: Option<String>, dirty: bool) -> Self {
        if commits_behind > 0 || dirty {
            Self::SourceDrift {
                commits_behind,
                latest_hash,
                dirty,
            }
        } else {
            Self::Current {
                comparison: CurrentComparison::Source { latest_hash },
            }
        }
    }

    pub fn unknown(reason: &'static str) -> Self {
        Self::Unknown {
            latest: None,
            reason,
            dirty: None,
        }
    }

    pub fn needs_attention(&self) -> bool {
        match self {
            Self::Current {
                comparison: CurrentComparison::Registry { latest, .. },
            } => latest.is_some(),
            Self::Current { .. } => false,
            _ => true,
        }
    }

    pub fn can_upgrade(&self) -> bool {
        matches!(self, Self::Outdated { .. } | Self::SourceDrift { .. })
    }

    pub fn installed_withdrawal(&self) -> Option<Withdrawal> {
        match self {
            Self::Outdated {
                installed_withdrawal,
                ..
            } => *installed_withdrawal,
            Self::Withdrawn {
                installed_withdrawal,
                ..
            } => Some(*installed_withdrawal),
            _ => None,
        }
    }

    pub fn reason(&self) -> Option<&'static str> {
        match self {
            Self::Unknown { reason, .. } | Self::NotChecked { reason } => Some(*reason),
            _ => None,
        }
    }

    /// The highest eligible registry release, independent of the update policy.
    pub fn latest(&self) -> Option<&Version> {
        match self {
            Self::Current {
                comparison: CurrentComparison::Registry { target, latest },
            } => Some(latest.as_deref().unwrap_or(target)),
            Self::Outdated { latest, .. } => Some(latest),
            Self::Unknown { latest, .. } | Self::Withdrawn { latest, .. } => latest.as_ref(),
            _ => None,
        }
    }

    pub fn target(&self) -> Option<&Version> {
        match self {
            Self::Current {
                comparison: CurrentComparison::Registry { target, .. },
            } => Some(target),
            Self::Outdated { target, .. } => Some(target),
            _ => None,
        }
    }

    pub fn severity(&self) -> Option<UpdateSeverity> {
        match self {
            Self::Outdated { severity, .. } => Some(*severity),
            _ => None,
        }
    }

    pub fn commits_behind(&self) -> Option<u64> {
        match self {
            Self::SourceDrift { commits_behind, .. } => Some(*commits_behind),
            Self::Current {
                comparison: CurrentComparison::Source { .. },
            } => Some(0),
            _ => None,
        }
    }

    pub fn dirty(&self) -> Option<bool> {
        match self {
            Self::SourceDrift { dirty, .. } => Some(*dirty),
            Self::Current {
                comparison: CurrentComparison::Source { .. },
            } => Some(false),
            Self::Unknown { dirty, .. } => *dirty,
            _ => None,
        }
    }
}

impl<P: Serialize> Serialize for GlobalCheck<P> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut row = serializer.serialize_struct("GlobalCheck", 10)?;
        let latest_hash = match &self.verdict {
            Verdict::SourceDrift { latest_hash, .. }
            | Verdict::Current {
                comparison: CurrentComparison::Source { latest_hash },
            } => latest_hash.as_deref(),
            _ => None,
        };
        let behind = self.verdict.commits_behind();
        row.serialize_field("package", &self.package)?;
        row.serialize_field("verdict", &self.verdict)?;
        // Both version keys are retained for existing global JSON consumers.
        // A failed lookup has no registry target or severity. Substituting
        // the installed version would falsely report a successful comparison.
        row.serialize_field("latest", &self.verdict.latest())?;
        row.serialize_field("latest_version", &self.verdict.latest())?;
        row.serialize_field("severity", &self.verdict.severity())?;
        row.serialize_field("latest_hash", &latest_hash)?;
        row.serialize_field("commits_behind", &behind)?;
        row.serialize_field("has_dirty_changes", &self.verdict.dirty())?;
        let has_update = self.verdict.severity().is_some() || behind.is_some_and(|n| n > 0);
        row.serialize_field("has_update", &has_update)?;
        let check_failed = matches!(&self.verdict, Verdict::Unknown { .. });
        row.serialize_field("check_failed", &check_failed)?;
        row.end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetch::{Registry, Release, package_info};

    fn registry_info(registry: Registry, versions: &[&str]) -> PackageInfo {
        package_info(
            registry,
            "test",
            versions.iter().map(|version| Release {
                version,
                published_at: None,
                withdrawal: None,
            }),
            false,
        )
        .expect("valid releases")
    }

    #[test]
    fn renders_shell_arguments_and_working_directory_once() {
        let command = CommandLine::new("git", ["pull", "--ff-only"])
            .then("installer", ["with spaces", "it's", "$HOME", ""])
            .in_directory("/path with 'quotes'");

        assert_eq!(
            command.to_string(),
            "(cd -- '/path with '\\''quotes'\\''' && git pull --ff-only && installer 'with spaces' 'it'\\''s' '$HOME' '')"
        );
    }

    #[test]
    fn same_major_requires_a_registry_answer_in_the_installed_epoch() {
        let installed = Version::new(1, 0, 0);
        for versions in [["2.0", "3.0"], ["1!1.0", "1!1.1"]] {
            let info = registry_info(Registry::PyPi, &versions);
            let verdict = Verdict::registry(Some(&installed), Some(&info), true);
            assert!(matches!(verdict, Verdict::Unknown { .. }));
            assert_eq!(verdict.target(), None);
        }
    }

    #[test]
    fn same_major_keeps_the_absolute_latest_visible_without_an_upgrade() {
        let installed = Version::new(1, 0, 0);
        for versions in [&["1.0.0", "2.0.0"][..], &["2.0.0"]] {
            let info = registry_info(Registry::PyPi, versions);
            let verdict = Verdict::registry(Some(&installed), Some(&info), true);
            assert!(verdict.needs_attention());
            assert!(!verdict.can_upgrade());
            let json = serde_json::to_value(GlobalCheck {
                package: "demo",
                verdict,
            })
            .expect("global JSON");
            assert_eq!(json["latest"], "2.0.0");
            assert_eq!(json["latest_version"], "2.0.0");
            assert_eq!(json["has_update"], false);
        }
    }

    #[test]
    fn registry_verdict_keeps_the_target_and_latest_together() {
        let installed = "1.2.0-rc1".parse().expect("valid installed version");
        let target: Version = "1.2.0".parse().expect("valid target");
        let latest: Version = "2.0.0".parse().expect("valid latest");
        let info = registry_info(Registry::PyPi, &["1.2.0", "2.0.0"]);

        assert!(matches!(
            Verdict::registry(Some(&installed), Some(&info), true),
            Verdict::Outdated { target: selected, latest: available, severity: UpdateSeverity::Patch, .. }
                if selected == target && available == latest
        ));

        let current = Verdict::registry(Some(&latest), Some(&info), false);
        assert!(!current.needs_attention());
        assert!(!current.can_upgrade());
        assert_eq!(current.target(), Some(&latest));
    }

    #[test]
    fn cargo_registry_ignores_build_metadata_when_checking_for_updates() {
        let installed = "0.9.34".parse().expect("valid installed version");
        let info = registry_info(Registry::Sparse, &["0.9.34+deprecated"]);

        for same_major in [false, true] {
            let verdict = Verdict::registry_with_syntax(
                Some(&installed),
                Some(&info),
                same_major,
                RequirementSyntax::Cargo,
            );
            assert!(matches!(verdict, Verdict::Current { .. }));
            assert!(!Verdict::registry(Some(&installed), Some(&info), same_major).can_upgrade());
        }

        let next: Version = "0.9.35+build".parse().expect("valid next version");
        let info = registry_info(Registry::Sparse, &["0.9.34+deprecated", "0.9.35+build"]);
        let verdict = Verdict::registry_with_syntax(
            Some(&installed),
            Some(&info),
            false,
            RequirementSyntax::Cargo,
        );
        assert!(matches!(
            verdict,
            Verdict::Outdated { target, latest, severity: UpdateSeverity::Patch, .. }
                if target == next && latest == next
        ));
    }

    #[test]
    fn registry_verdict_reports_withdrawal_with_or_without_an_update() {
        let installed = "2.0.0-rc.1".parse().expect("valid installed version");
        for next in [None, Some("2.0.0-rc.5")] {
            let info = package_info(
                Registry::Npm,
                "test",
                std::iter::once(Release {
                    version: "2.0.0-rc.1",
                    published_at: None,
                    withdrawal: Some(Withdrawal::Deprecated),
                })
                .chain(next.map(|version| Release {
                    version,
                    published_at: None,
                    withdrawal: None,
                })),
                false,
            )
            .expect("valid releases");
            let verdict = Verdict::registry(Some(&installed), Some(&info), false);
            assert!(verdict.needs_attention());
            assert_eq!(verdict.installed_withdrawal(), Some(Withdrawal::Deprecated));
            assert_eq!(
                verdict.target().map(|version| version.original.as_str()),
                next
            );
            assert_eq!(verdict.can_upgrade(), next.is_some());
        }
    }

    #[test]
    fn registry_severity_uses_full_version_ordering() {
        for (installed, latest, expected) in [
            ("1.2.3", "1.2.3.4", Some(UpdateSeverity::Patch)),
            ("1.2.0", "1.2.0.post1", Some(UpdateSeverity::Patch)),
            ("2024.1", "1!0.1", Some(UpdateSeverity::Major)),
            ("1.2.3", "1.1.9", None),
        ] {
            let installed = installed.parse().expect("valid installed version");
            let latest = latest.parse().expect("valid latest version");
            assert_eq!(
                Verdict::compare(&installed, &latest, &latest).severity(),
                expected
            );
        }
    }

    #[test]
    fn indeterminate_verdicts_need_attention_but_cannot_upgrade() {
        let installed = "1.0.0".parse().expect("valid installed version");
        let not_checked = Verdict::registry(None, None, false);
        let unknown = Verdict::registry(Some(&installed), None, false);
        assert!(matches!(not_checked, Verdict::NotChecked { .. }));
        assert!(matches!(unknown, Verdict::Unknown { .. }));

        for verdict in [not_checked, unknown] {
            assert!(verdict.needs_attention());
            assert!(!verdict.can_upgrade());
            assert!(verdict.target().is_none());
            assert!(verdict.severity().is_none());
        }
    }
}
