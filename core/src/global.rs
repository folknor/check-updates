use crate::{DependencyResolver, PackageInfo, UpdateSeverity, Version};
use serde::ser::SerializeStruct;
use serde::{Serialize, Serializer};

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
        reason: &'static str,
        dirty: Option<bool>,
    },
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum CurrentComparison {
    Registry { target: Version },
    Source { latest_hash: Option<String> },
}

impl Verdict {
    pub fn registry(
        installed: Option<&Version>,
        info: Option<&PackageInfo>,
        same_major: bool,
    ) -> Self {
        let Some(installed) = installed else {
            return Self::NotChecked {
                reason: "installed version unavailable",
            };
        };
        let Some(info) = info else {
            return Self::unknown("registry lookup failed");
        };
        let target = if same_major {
            info.versions
                .iter()
                .filter(|version| version.major == installed.major)
                .max()
                .unwrap_or(installed)
        } else {
            &info.latest
        };
        Self::compare(installed, target, &info.latest)
    }

    pub fn compare(installed: &Version, target: &Version, latest: &Version) -> Self {
        match DependencyResolver::calculate_severity(Some(installed), Some(target)) {
            Some(severity) => Self::Outdated {
                target: target.clone(),
                latest: latest.clone(),
                severity,
            },
            None => Self::Current {
                comparison: CurrentComparison::Registry {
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
            reason,
            dirty: None,
        }
    }

    pub fn needs_attention(&self) -> bool {
        !matches!(self, Self::Current { .. })
    }

    pub fn can_upgrade(&self) -> bool {
        matches!(self, Self::Outdated { .. } | Self::SourceDrift { .. })
    }

    pub fn reason(&self) -> Option<&'static str> {
        match self {
            Self::Unknown { reason, .. } | Self::NotChecked { reason } => Some(*reason),
            _ => None,
        }
    }

    pub fn target(&self) -> Option<&Version> {
        match self {
            Self::Current {
                comparison: CurrentComparison::Registry { target },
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
        row.serialize_field("latest", &self.verdict.target())?;
        row.serialize_field("latest_version", &self.verdict.target())?;
        row.serialize_field("severity", &self.verdict.severity())?;
        row.serialize_field("latest_hash", &latest_hash)?;
        row.serialize_field("commits_behind", &behind)?;
        row.serialize_field("has_dirty_changes", &self.verdict.dirty())?;
        let has_update = self.verdict.severity().is_some() || behind.is_some_and(|n| n > 0);
        row.serialize_field("has_update", &has_update)?;
        row.serialize_field("check_failed", &self.verdict.reason().is_some())?;
        row.end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_verdict_keeps_the_target_and_latest_together() {
        let installed = "1.2.0-rc1".parse().expect("valid installed version");
        let target: Version = "1.2.0".parse().expect("valid target");
        let latest: Version = "2.0.0".parse().expect("valid latest");
        let info = PackageInfo {
            name: "test".to_string(),
            versions: vec![target.clone(), latest.clone()],
            latest: latest.clone(),
            latest_stable: Some(latest.clone()),
            published_at: Default::default(),
        };

        assert!(matches!(
            Verdict::registry(Some(&installed), Some(&info), true),
            Verdict::Outdated { target: selected, latest: available, severity: UpdateSeverity::Patch }
                if selected == target && available == latest
        ));

        let current = Verdict::registry(Some(&latest), Some(&info), false);
        assert!(!current.needs_attention());
        assert!(!current.can_upgrade());
        assert_eq!(current.target(), Some(&latest));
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
