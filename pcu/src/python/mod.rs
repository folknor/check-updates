//! Python toolchain checks, divided by subject:
//!
//! - [`releases`]: uv's catalog of downloadable CPython builds, and the `uv`
//!   queries the other two read.
//! - [`interpreter`]: which Python a report is about.
//! - [`installed`]: the Pythons uv lists as installed, one verdict per series.
//!
//! This module joins the first two into the one-line header above a report.

pub mod installed;
pub mod interpreter;
pub mod releases;

use check_updates_core::Version;
use interpreter::{Interpreter, PythonContext};
use releases::{PythonCatalog, UvPythonError};

/// Why the newest Python for an interpreter is not known.
#[derive(Debug, Clone, thiserror::Error)]
pub enum PythonUnknown {
    #[error("Python release checks are unavailable for {0}")]
    Unsupported(String),
    #[error("Python release checks are unavailable for free-threaded builds")]
    FreeThreaded,
    #[error(transparent)]
    Catalog(#[from] UvPythonError),
}

/// What uv's catalog says about one interpreter.
#[derive(Debug, Clone)]
#[expect(
    clippy::large_enum_variant,
    reason = "one value per run; boxing would only add a hop"
)]
pub enum LatestPython {
    Unknown(PythonUnknown),
    /// The catalog was read. Either answer can still be absent: the series may
    /// have no eligible build, and a catalog can hold only builds the
    /// prerelease policy excludes.
    Known {
        in_series: Option<Version>,
        newest: Option<Version>,
    },
}

/// The interpreter a report is about, and its newest available Python.
#[derive(Debug, Clone)]
pub struct PythonInfo {
    pub interpreter: Interpreter,
    pub latest: LatestPython,
}

/// The header's subject and answer, and why other interpreters were skipped.
#[derive(Debug, Default)]
pub struct PythonReport {
    pub info: Option<PythonInfo>,
    pub diagnostics: Vec<String>,
}

/// Describe the Python for `context` and look up its newest release.
///
/// Runs subprocesses and blocks; callers put it on a blocking thread.
pub fn python_report(context: PythonContext<'_>, include_prerelease: bool) -> PythonReport {
    let detection = interpreter::detect(context);
    PythonReport {
        info: detection.interpreter.map(|interpreter| {
            let latest = latest_for(&interpreter, || PythonCatalog::load(include_prerelease));
            PythonInfo {
                interpreter,
                latest,
            }
        }),
        diagnostics: detection.diagnostics,
    }
}

/// Only a default CPython build can be compared with uv's CPython catalog: a
/// PyPy reports its language version, and a free-threaded build ships on its
/// own schedule.
fn latest_for(
    interpreter: &Interpreter,
    catalog: impl FnOnce() -> Result<PythonCatalog, UvPythonError>,
) -> LatestPython {
    if interpreter.implementation != "cpython" {
        return LatestPython::Unknown(PythonUnknown::Unsupported(
            interpreter.implementation.clone(),
        ));
    }
    if interpreter.free_threaded {
        return LatestPython::Unknown(PythonUnknown::FreeThreaded);
    }
    match catalog() {
        Ok(catalog) => LatestPython::Known {
            in_series: catalog.newest_in_series(&interpreter.version),
            newest: catalog.newest(&interpreter.version),
        },
        Err(e) => LatestPython::Unknown(e.into()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use interpreter::PythonSource;
    use std::path::PathBuf;
    use std::str::FromStr;

    fn interpreter(implementation: &str, free_threaded: bool) -> Interpreter {
        Interpreter {
            version: Version::from_str("3.12.2").unwrap(),
            source: PythonSource::OnPath(PathBuf::from("/usr/bin/python3")),
            implementation: implementation.to_string(),
            free_threaded,
        }
    }

    #[test]
    fn only_default_cpython_is_compared_with_the_catalog() {
        let never = || -> Result<PythonCatalog, UvPythonError> { panic!("catalog consulted") };
        assert!(matches!(
            latest_for(&interpreter("pypy", false), never),
            LatestPython::Unknown(PythonUnknown::Unsupported(name)) if name == "pypy"
        ));
        assert!(matches!(
            latest_for(&interpreter("cpython", true), never),
            LatestPython::Unknown(PythonUnknown::FreeThreaded)
        ));
    }

    #[test]
    fn a_missing_uv_is_unknown_with_its_reason() {
        let latest = latest_for(&interpreter("cpython", false), || {
            Err(UvPythonError::NotInstalled)
        });
        let LatestPython::Unknown(reason) = latest else {
            panic!("expected unknown");
        };
        assert!(reason.to_string().contains("not installed"));
    }
}
