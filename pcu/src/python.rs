use crate::uv_python::{PythonReleases, UvPythonDiscovery, uv_python_list};
use check_updates_core::Version;
use std::path::PathBuf;
use std::process::Command;
use std::str::FromStr;

/// Where the reported "current" Python came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PythonSource {
    /// An active virtualenv (`VIRTUAL_ENV`) or a project-local `.venv`
    Venv(PathBuf),
    /// Whatever `python3`/`python` resolves to on PATH
    Path(String),
}

/// Information about the Python environment
#[derive(Debug, Clone)]
pub struct PythonInfo {
    /// Current Python version
    pub current: Version,
    /// Which interpreter `current` was read from
    pub source: PythonSource,
    /// Latest available patch *within the current major.minor series*.
    ///
    /// This is deliberately not the newest Python in existence: it is the
    /// version you get by upgrading in place. Callers must not render its
    /// absence, or equality with `current`, as "(latest)" without qualification
    /// - see `latest_overall`.
    pub latest: Option<Version>,
    /// Newest version uv knows about across *all* series. When this is greater
    /// than `latest`, the interpreter is up to date within its series but a
    /// newer series exists.
    pub latest_overall: Option<Version>,
    /// Why the latest-version lookup could not run, if it could not. When this
    /// is `Some`, `latest` being `None` means "unknown", not "up to date".
    pub latest_unknown_reason: Option<String>,
}

impl PythonInfo {
    /// Check if an update is available
    pub fn has_update(&self) -> bool {
        if let Some(ref latest) = self.latest {
            latest > &self.current
        } else {
            false
        }
    }

    /// Is the interpreter current within its series, with a newer series out?
    pub fn newer_series_available(&self) -> bool {
        match (&self.latest, &self.latest_overall) {
            (Some(latest), Some(overall)) => overall > latest,
            _ => false,
        }
    }
}

/// The interpreter of the active virtualenv, if there is one.
fn venv_interpreter() -> Option<PathBuf> {
    let roots = std::env::var("VIRTUAL_ENV")
        .ok()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .into_iter()
        .chain(std::iter::once(PathBuf::from(".venv")));

    for root in roots {
        for rel in ["bin/python", "Scripts/python.exe"] {
            let candidate = root.join(rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Read `--version` from one interpreter.
///
/// Python 2 prints `--version` to *stderr*, not stdout, so both streams have to
/// be inspected: reading stdout only made the `python` fallback - which exists
/// precisely to catch Python 2 - unable to ever succeed.
fn version_of(program: &std::ffi::OsStr) -> Option<Version> {
    let output = Command::new(program).arg("--version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    for stream in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(stream);
        if let Some(version_str) = text.trim().strip_prefix("Python ")
            && let Ok(version) = Version::from_str(version_str.split_whitespace().next()?)
        {
            return Some(version);
        }
    }
    None
}

/// Detect the current Python version
///
/// Prefers the project's virtualenv over PATH: the header this feeds sits above
/// a project's dependency table, so reporting a global `python3` there would
/// describe a different environment than the one the table is about.
pub fn detect_python_version() -> Option<(Version, PythonSource)> {
    if let Some(path) = venv_interpreter()
        && let Some(version) = version_of(path.as_os_str())
    {
        return Some((version, PythonSource::Venv(path)));
    }

    for cmd in ["python3", "python"] {
        if let Some(version) = version_of(std::ffi::OsStr::new(cmd)) {
            return Some((version, PythonSource::Path(cmd.to_string())));
        }
    }

    None
}

/// Latest CPython versions uv knows about (in the given series, and overall).
///
/// Uses uv's own list of available builds, since endoflife.date may report
/// versions that uv hasn't built yet.
pub fn fetch_latest_python_versions(
    current: &Version,
) -> Result<(Option<Version>, Option<Version>), String> {
    let stdout = uv_python_list().map_err(|e| e.to_string())?;
    latest_from_listing(current, stdout)
}

fn latest_from_listing(
    current: &Version,
    listing: &str,
) -> Result<(Option<Version>, Option<Version>), String> {
    let rows = UvPythonDiscovery::new().parse_uv_python_list(listing);
    let releases = PythonReleases::from_listing(&rows).map_err(|e| e.to_string())?;
    Ok((
        releases.latest_in_series(current).cloned(),
        releases.latest_overall().cloned(),
    ))
}

/// Query the same interpreter that supplied the displayed version.
fn implementation_of(source: &PythonSource) -> Option<String> {
    let program = match source {
        PythonSource::Venv(path) => path.as_os_str(),
        PythonSource::Path(command) => std::ffi::OsStr::new(command),
    };
    // Older interpreters, including Python 2, lack sys.implementation.
    // Remove the working directory from the import path before the fallback.
    let script = concat!(
        "import sys\n",
        "if hasattr(sys, 'implementation'):\n",
        "    print(sys.implementation.name)\n",
        "else:\n",
        "    sys.path = [path for path in sys.path if path]\n",
        "    import platform\n",
        "    print(platform.python_implementation().lower())",
    );
    let output = Command::new(program)
        .args(["-E", "-S", "-c", script])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let implementation = std::str::from_utf8(&output.stdout).ok()?.trim();
    if implementation.is_empty() {
        return None;
    }
    Some(implementation.to_string())
}

fn require_cpython(implementation: Option<&str>) -> Result<(), String> {
    match implementation {
        Some("cpython") => Ok(()),
        Some(name) => Err(format!("Python release checks are unavailable for {name}")),
        None => Err("could not determine the Python interpreter implementation".to_string()),
    }
}

/// Get Python info (current version and optionally latest available)
pub fn get_python_info(check_latest: bool) -> Option<PythonInfo> {
    let (current, source) = detect_python_version()?;

    let (latest, latest_overall, latest_unknown_reason) = if check_latest {
        let implementation = implementation_of(&source);
        match require_cpython(implementation.as_deref())
            .and_then(|()| fetch_latest_python_versions(&current))
        {
            Ok((latest, overall)) => (latest, overall, None),
            Err(reason) => (None, None, Some(reason)),
        }
    } else {
        (None, None, None)
    };

    Some(PythonInfo {
        current,
        source,
        latest,
        latest_overall,
        latest_unknown_reason,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn test_detect_python_version() {
        // This test depends on Python being installed
        let version = detect_python_version();
        // We just check it returns something reasonable
        if let Some((v, _)) = version {
            assert!(v.major >= 2);
        }
    }

    fn info(current: &str, latest: Option<&str>, overall: Option<&str>) -> PythonInfo {
        PythonInfo {
            current: Version::from_str(current).unwrap(),
            source: PythonSource::Path("python3".to_string()),
            latest: latest.map(|v| Version::from_str(v).unwrap()),
            latest_overall: overall.map(|v| Version::from_str(v).unwrap()),
            latest_unknown_reason: None,
        }
    }

    #[test]
    fn test_python_info_has_update() {
        assert!(info("3.11.0", Some("3.13.1"), None).has_update());
        assert!(!info("3.13.1", Some("3.13.1"), None).has_update());
        assert!(!info("3.11.0", None, None).has_update());
    }

    #[test]
    fn newer_series_is_distinguished_from_out_of_date() {
        let up_to_date_in_series = info("3.11.14", Some("3.11.14"), Some("3.14.1"));
        assert!(!up_to_date_in_series.has_update());
        assert!(up_to_date_in_series.newer_series_available());

        let newest = info("3.14.1", Some("3.14.1"), Some("3.14.1"));
        assert!(!newest.newer_series_available());
    }

    // The false negative global mode already refuses: with no download-available
    // rows the maximum over the listing is the installed interpreter itself, so
    // reporting it as "latest" would assert something the listing did not say.
    #[test]
    fn listing_without_download_rows_is_unknown_not_up_to_date() {
        let listing = "cpython-3.12.2-linux-x86_64-gnu    /usr/bin/python3.12\ncpython-3.12.99-linux-x86_64-gnu    some-marker\n";
        let err = latest_from_listing(&Version::from_str("3.12.2").unwrap(), listing).unwrap_err();
        assert!(err.contains("no download-available rows"));
    }

    #[test]
    fn download_rows_give_both_in_series_and_overall_latest() {
        let listing = "cpython-3.12.2-linux-x86_64-gnu    /usr/bin/python3.12\ncpython-3.12.12-linux-x86_64-gnu    <download available>\ncpython-3.14.1-linux-x86_64-gnu    <download available>\ncpython-3.99.0-linux-x86_64-gnu    unknown status\n";
        let (in_series, overall) =
            latest_from_listing(&Version::from_str("3.12.2").unwrap(), listing).unwrap();
        assert_eq!(in_series.unwrap().to_string(), "3.12.12");
        assert_eq!(overall.unwrap().to_string(), "3.14.1");
    }

    #[test]
    fn only_cpython_can_use_the_cpython_release_catalog() {
        assert!(require_cpython(Some("cpython")).is_ok());
        assert!(require_cpython(Some("pypy")).unwrap_err().contains("pypy"));
        assert!(require_cpython(None).is_err());
    }

    #[test]
    fn unknown_latest_carries_a_reason() {
        let mut i = info("3.11.14", None, None);
        i.latest_unknown_reason = Some("`uv` is not installed or not on PATH".to_string());
        assert!(!i.has_update());
        assert!(i.latest_unknown_reason.is_some());
    }
}
