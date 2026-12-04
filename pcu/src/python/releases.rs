//! uv's catalog of downloadable CPython builds, and the runner for the `uv`
//! subcommands the Python checks read.
//!
//! The catalog comes from `uv python list --only-downloads --all-versions`, not
//! from the default listing. The default listing mixes installed interpreters
//! with downloads and shows one download per series, dropping a download whose
//! slot an installation already occupies. An installed interpreter is not
//! evidence of a build uv can fetch (a distribution's Python can be newer than
//! anything uv offers), so release data reads downloads only, every version
//! of them, and the installed inventory is a separate listing.

use crate::launcher::missing_launcher;
use check_updates_core::Version;
use check_updates_core::fetch::{PrereleasePolicy, Registry, Release, Releases, package_info};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::process::Command;
use std::str::FromStr;
use std::sync::OnceLock;

/// Why a `uv` query did not produce a usable answer.
///
/// `NotInstalled` is the benign case: a machine without uv has no uv-managed
/// Pythons, and the global table reports nothing rather than an error.
#[derive(Debug, Clone, thiserror::Error)]
pub enum UvPythonError {
    #[error("`uv` is not installed or not on PATH")]
    NotInstalled,
    #[error("`{command}` failed ({status}): {stderr}")]
    CommandFailed {
        command: &'static str,
        status: String,
        stderr: String,
    },
    #[error("`{command}` printed output pcu cannot read: {detail}")]
    Malformed {
        command: &'static str,
        detail: String,
    },
    #[error(
        "`uv python list --only-downloads` listed no CPython downloads, so the latest available Python is unknown (is `python-preference = only-system` in effect?)"
    )]
    NoDownloadBaseline,
    #[error("`uv python list` reported an unreadable version for {key}")]
    UnreadableVersion { key: String },
    #[error("cannot tell whether {path} is uv-managed: {detail}")]
    OwnershipUnknown { path: String, detail: String },
}

/// One `uv` invocation whose outcome is cached for the life of the process.
///
/// The cache stores a failure as well as a success, so every caller sees the
/// same explicit error rather than a second attempt that might answer
/// differently.
pub(crate) struct UvQuery {
    args: &'static [&'static str],
    display: &'static str,
    outcome: OnceLock<Result<String, UvPythonError>>,
}

impl UvQuery {
    const fn new(args: &'static [&'static str], display: &'static str) -> Self {
        Self {
            args,
            display,
            outcome: OnceLock::new(),
        }
    }

    pub(crate) fn stdout(&self) -> Result<&str, UvPythonError> {
        self.outcome
            .get_or_init(|| match Command::new("uv").args(self.args).output() {
                Ok(output) if output.status.success() => {
                    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
                }
                Ok(output) => Err(UvPythonError::CommandFailed {
                    command: self.display,
                    status: output
                        .status
                        .code()
                        .map_or_else(|| "signal".to_string(), |c| c.to_string()),
                    stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
                }),
                Err(e) if missing_launcher("uv", &e) => Err(UvPythonError::NotInstalled),
                Err(e) => Err(UvPythonError::CommandFailed {
                    command: self.display,
                    status: "spawn failed".to_string(),
                    stderr: e.to_string(),
                }),
            })
            .as_ref()
            .map(String::as_str)
            .map_err(Clone::clone)
    }

    pub(crate) fn display(&self) -> &'static str {
        self.display
    }
}

pub(crate) static CATALOG: UvQuery = UvQuery::new(
    &[
        "python",
        "list",
        "--only-downloads",
        "--all-versions",
        "--output-format",
        "json",
    ],
    "uv python list --only-downloads --all-versions --output-format json",
);

pub(crate) static INVENTORY: UvQuery = UvQuery::new(
    &[
        "python",
        "list",
        "--only-installed",
        "--output-format",
        "json",
    ],
    "uv python list --only-installed --output-format json",
);

pub(crate) static MANAGED_ROOT: UvQuery = UvQuery::new(&["python", "dir"], "uv python dir");

/// One row of `uv python list --output-format json`.
#[derive(Debug, Deserialize)]
pub(crate) struct UvListEntry {
    /// `cpython-3.12.4-linux-x86_64-gnu`, with `+freethreaded` and similar
    /// variant suffixes after the version.
    pub(crate) key: String,
    pub(crate) version: String,
    /// The interpreter as uv displays it; absent for downloads.
    pub(crate) path: Option<String>,
    /// Present for downloads.
    pub(crate) url: Option<String>,
}

impl UvListEntry {
    /// Is this the default build of CPython?
    ///
    /// Read from the key rather than the `variant` field: the key's spelling
    /// (`cpython-<version>[+<variant>]-...`) is the one uv also prints in its
    /// text listing. Free-threaded and debug builds are separate products with
    /// their own release cadence and are not compared with the default build.
    pub(crate) fn is_default_cpython(&self) -> bool {
        self.key
            .strip_prefix("cpython-")
            .and_then(|rest| rest.split('-').next())
            .is_some_and(|version| !version.contains('+'))
    }

    pub(crate) fn parsed_version(&self) -> Result<Version, UvPythonError> {
        Version::from_str(&self.version).map_err(|_| UvPythonError::UnreadableVersion {
            key: self.key.clone(),
        })
    }
}

pub(crate) fn parse_listing(
    command: &'static str,
    json: &str,
) -> Result<Vec<UvListEntry>, UvPythonError> {
    serde_json::from_str(json).map_err(|e| UvPythonError::Malformed {
        command,
        detail: e.to_string(),
    })
}

/// A Python release series, `major.minor`.
///
/// Ordered numerically, so 3.9 sorts below 3.10. Serialized as the `3.11`
/// string the global JSON has always carried.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PythonSeries {
    pub major: u64,
    pub minor: u64,
}

impl PythonSeries {
    pub fn of(version: &Version) -> Self {
        Self {
            major: version.major,
            minor: version.minor,
        }
    }
}

impl fmt::Display for PythonSeries {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

impl Serialize for PythonSeries {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// The CPython builds uv can download, under the run's prerelease setting.
///
/// Cannot exist without at least one download: an empty catalog would make
/// every interpreter look current.
#[derive(Debug, Clone)]
pub struct PythonCatalog {
    releases: Releases,
}

impl PythonCatalog {
    /// Read the catalog for this run, running uv at most once per process.
    pub fn load(include_prerelease: bool) -> Result<Self, UvPythonError> {
        Self::from_json(CATALOG.stdout()?, include_prerelease)
    }

    pub(crate) fn from_json(json: &str, include_prerelease: bool) -> Result<Self, UvPythonError> {
        let entries = parse_listing(CATALOG.display(), json)?;
        let mut versions = Vec::new();
        for entry in entries
            .iter()
            .filter(|entry| entry.url.is_some() && entry.is_default_cpython())
        {
            entry.parsed_version()?;
            versions.push(entry.version.as_str());
        }
        let releases = package_info(
            Registry::PyPi,
            "python",
            versions.into_iter().map(|version| Release {
                version,
                published_at: None,
                withdrawal: None,
            }),
            include_prerelease,
        )
        .map_err(|_| UvPythonError::NoDownloadBaseline)?;
        Ok(Self { releases })
    }

    /// The newest eligible build in `anchor`'s series.
    ///
    /// Prereleases are eligible under `--pre-release`, or when they share the
    /// release tuple of `anchor` itself: an interpreter at 3.14.0b1 may move to
    /// 3.14.0rc1 without the flag, but not to an alpha of 3.15.
    pub fn newest_in_series(&self, anchor: &Version) -> Option<Version> {
        let series = PythonSeries::of(anchor);
        let policy = PrereleasePolicy::new(Some(anchor), None, None);
        self.releases
            .candidates(&policy)
            .rev()
            .find(|version| PythonSeries::of(version) == series)
            .cloned()
    }

    /// The newest eligible build in any series, under `anchor`'s eligibility.
    pub fn newest(&self, anchor: &Version) -> Option<Version> {
        let policy = PrereleasePolicy::new(Some(anchor), None, None);
        self.releases.latest(&policy).cloned()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn download(version: &str) -> String {
        format!(
            r#"{{"key":"cpython-{version}-linux-x86_64-gnu","version":"{version}","path":null,"url":"https://example.invalid/{version}.tar.gz"}}"#
        )
    }

    fn catalog(versions: &[&str], include_prerelease: bool) -> PythonCatalog {
        let rows: Vec<_> = versions.iter().map(|v| download(v)).collect();
        PythonCatalog::from_json(&format!("[{}]", rows.join(",")), include_prerelease).unwrap()
    }

    fn v(s: &str) -> Version {
        Version::from_str(s).unwrap()
    }

    #[test]
    fn newest_in_series_and_overall_are_separate_answers() {
        let catalog = catalog(&["3.12.4", "3.12.12", "3.14.1"], false);
        assert_eq!(
            catalog.newest_in_series(&v("3.12.2")).unwrap().to_string(),
            "3.12.12"
        );
        assert_eq!(catalog.newest(&v("3.12.2")).unwrap().to_string(), "3.14.1");
        assert!(catalog.newest_in_series(&v("3.9.1")).is_none());
    }

    #[test]
    fn an_alpha_of_the_next_series_needs_the_flag() {
        let without = catalog(&["3.14.1", "3.15.0a2"], false);
        assert_eq!(without.newest(&v("3.14.1")).unwrap().to_string(), "3.14.1");

        let with = catalog(&["3.14.1", "3.15.0a2"], true);
        assert_eq!(with.newest(&v("3.14.1")).unwrap().to_string(), "3.15.0a2");
    }

    #[test]
    fn an_installed_prerelease_admits_its_own_release_only() {
        let catalog = catalog(&["3.14.0rc1", "3.15.0a1"], false);
        let installed = v("3.14.0b1");
        assert_eq!(
            catalog.newest_in_series(&installed).unwrap().to_string(),
            "3.14.0rc1"
        );
        assert_eq!(catalog.newest(&installed).unwrap().to_string(), "3.14.0rc1");
    }

    #[test]
    fn a_series_with_only_ineligible_builds_has_no_answer() {
        let catalog = catalog(&["3.13.5", "3.14.1a1"], false);
        assert!(catalog.newest_in_series(&v("3.14.0b1")).is_none());
    }

    #[test]
    fn variants_and_other_implementations_are_not_release_evidence() {
        let json = r#"[
            {"key":"cpython-3.14.2+freethreaded-linux-x86_64-gnu","version":"3.14.2","path":null,"url":"u"},
            {"key":"pypy-3.11.13-linux-x86_64-gnu","version":"3.11.13","path":null,"url":"u"},
            {"key":"cpython-3.13.5-linux-x86_64-gnu","version":"3.13.5","path":null,"url":"u"}
        ]"#;
        let catalog = PythonCatalog::from_json(json, false).unwrap();
        assert_eq!(catalog.newest(&v("3.13.0")).unwrap().to_string(), "3.13.5");
    }

    #[test]
    fn a_catalog_without_downloads_is_an_error_not_up_to_date() {
        let json = r#"[{"key":"cpython-3.12.2-linux-x86_64-gnu","version":"3.12.2","path":"/usr/bin/python3.12","url":null}]"#;
        assert!(matches!(
            PythonCatalog::from_json(json, false),
            Err(UvPythonError::NoDownloadBaseline)
        ));
        assert!(matches!(
            PythonCatalog::from_json("[]", false),
            Err(UvPythonError::NoDownloadBaseline)
        ));
    }

    #[test]
    fn an_unreadable_download_version_is_reported() {
        let json = r#"[{"key":"cpython-weird-linux-x86_64-gnu","version":"weird","path":null,"url":"u"},
            {"key":"cpython-3.12.4-linux-x86_64-gnu","version":"3.12.4","path":null,"url":"u"}]"#;
        assert!(matches!(
            PythonCatalog::from_json(json, false),
            Err(UvPythonError::UnreadableVersion { key }) if key == "cpython-weird-linux-x86_64-gnu"
        ));
    }

    #[test]
    fn text_output_is_malformed_not_empty() {
        assert!(matches!(
            PythonCatalog::from_json(
                "cpython-3.12.4-linux-x86_64-gnu    <download available>\n",
                false
            ),
            Err(UvPythonError::Malformed { .. })
        ));
    }

    #[test]
    fn series_order_numerically_and_serialize_as_text() {
        let older = PythonSeries::of(&v("3.9.18"));
        let newer = PythonSeries::of(&v("3.10.1"));
        assert!(older < newer);
        assert_eq!(serde_json::to_string(&newer).unwrap(), r#""3.10""#);
    }
}
