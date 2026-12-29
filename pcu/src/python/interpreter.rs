//! Which Python a report is about.
//!
//! The header identifies the interpreter it found. For uv projects the
//! search starts at the workspace environment, then falls back to the
//! shell's active environment and the first usable interpreter on PATH.

use check_updates_core::Version;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;

/// What a run is reporting on.
#[derive(Debug, Clone, Copy)]
pub enum PythonContext<'a> {
    /// A project directory. Prefer its environment over the shell's.
    Project(&'a Path),
    /// The machine. No virtual environment, active or local, describes it.
    Global,
}

/// Where the reported interpreter was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PythonSource {
    /// The local .venv or the environment configured for a uv project.
    LocalEnvironment(PathBuf),
    /// The environment named by `VIRTUAL_ENV`
    ActiveEnvironment(PathBuf),
    /// The first usable interpreter on PATH
    OnPath(PathBuf),
}

/// An interpreter, as it describes itself.
#[derive(Debug, Clone)]
pub struct Interpreter {
    pub version: Version,
    pub source: PythonSource,
    /// `sys.implementation.name`, e.g. `cpython` or `pypy`
    pub implementation: String,
    /// A free-threaded build, which uv ships as a separate product
    pub free_threaded: bool,
}

/// The chosen interpreter, and why other candidates were passed over.
///
/// The diagnostics are kept even when no interpreter was found: that is when
/// they explain the missing header.
#[derive(Debug, Default)]
pub struct Detection {
    pub interpreter: Option<Interpreter>,
    pub diagnostics: Vec<String>,
}

/// What the probe reports about an interpreter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Probe {
    pub(crate) implementation: String,
    pub(crate) version: Version,
    pub(crate) in_venv: bool,
    pub(crate) free_threaded: bool,
}

const PROBE_MARKER: &str = "pcu-probe";

/// Runs under `-I`, so neither the working directory nor `PYTHON*` variables
/// shape it, while `site` still runs and sets the prefixes a venv check reads
/// on interpreters before 3.14. `-I` needs Python 3.4; older interpreters fail
/// the probe and are reported as skipped. Startup hooks in the environment can
/// print too, so the answer is the one line carrying the marker.
const PROBE_SCRIPT: &str = concat!(
    "import sys\n",
    "try:\n",
    "    import sysconfig\n",
    "    ft = bool(sysconfig.get_config_var('Py_GIL_DISABLED'))\n",
    "except Exception:\n",
    "    ft = False\n",
    "venv = hasattr(sys, 'real_prefix') or sys.prefix != getattr(sys, 'base_prefix', sys.prefix)\n",
    "v = sys.version_info\n",
    "level = {'alpha': 'a', 'beta': 'b', 'candidate': 'rc'}.get(v.releaselevel, '')\n",
    "version = '%d.%d.%d' % (v[0], v[1], v[2]) + (level + str(v[4]) if level else '')\n",
    "sys.stdout.write('\\npcu-probe %s %s %d %d\\n' % (sys.implementation.name, version, venv, ft))\n",
);

fn probe(program: &Path) -> Result<Probe, String> {
    let output = Command::new(program)
        .args(["-I", "-c", PROBE_SCRIPT])
        .output()
        .map_err(|e| format!("could not run ({e})"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim().lines().last().unwrap_or("no stderr output");
        return Err(format!("probe exited with {} ({detail})", output.status));
    }
    parse_probe(&String::from_utf8_lossy(&output.stdout))
}

pub(crate) fn parse_probe(stdout: &str) -> Result<Probe, String> {
    let line = stdout
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix(PROBE_MARKER)?.strip_prefix(' '))
        .ok_or_else(|| "probe printed no answer".to_string())?;
    let fields: Vec<_> = line.split_whitespace().collect();
    let [implementation, version, in_venv, free_threaded] = fields.as_slice() else {
        return Err(format!("probe printed an unreadable answer: {line}"));
    };
    let version = Version::from_str(version)
        .map_err(|_| format!("probe printed an unreadable version: {version}"))?;
    Ok(Probe {
        implementation: (*implementation).to_string(),
        version,
        in_venv: *in_venv == "1",
        free_threaded: *free_threaded == "1",
    })
}

/// The process environment detection reads, separated out for tests.
pub(crate) struct Environment {
    uv_project_environment: Option<PathBuf>,
    pub(crate) virtual_env: Option<PathBuf>,
    pub(crate) path: Vec<PathBuf>,
}

impl Environment {
    fn current() -> Self {
        Self {
            uv_project_environment: std::env::var_os("UV_PROJECT_ENVIRONMENT")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            virtual_env: std::env::var_os("VIRTUAL_ENV")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            path: std::env::var_os("PATH")
                .map(|path| std::env::split_paths(&path).collect())
                .unwrap_or_default(),
        }
    }
}

/// Find the interpreter a report should describe.
pub fn detect(context: PythonContext<'_>) -> Detection {
    detect_with(context, &Environment::current(), Path::is_file, probe)
}

fn environment_interpreter(root: &Path, exists: &impl Fn(&Path) -> bool) -> Option<PathBuf> {
    ["bin/python", "Scripts/python.exe"]
        .into_iter()
        .map(|rel| root.join(rel))
        .find(|candidate| exists(candidate))
}

pub(crate) fn detect_with(
    context: PythonContext<'_>,
    env: &Environment,
    exists: impl Fn(&Path) -> bool,
    probe: impl Fn(&Path) -> Result<Probe, String>,
) -> Detection {
    let mut detection = Detection::default();
    let mut accept = |program: PathBuf, source: PythonSource, require_venv: Option<bool>| {
        match probe(&program) {
            Ok(found) if require_venv.is_some_and(|venv| venv != found.in_venv) => {
                if found.in_venv {
                    None
                } else {
                    detection.diagnostics.push(format!(
                        "Python at {} is not a virtual environment; skipped",
                        program.display()
                    ));
                    None
                }
            }
            Ok(found) => Some(Interpreter {
                version: found.version,
                source,
                implementation: found.implementation,
                free_threaded: found.free_threaded,
            }),
            Err(reason) => {
                detection.diagnostics.push(format!(
                    "Python at {}: {reason}; skipped",
                    program.display()
                ));
                None
            }
        }
    };

    let mut found = None;
    if let PythonContext::Project(project) = context {
        let local =
            crate::detector::project_environment(project, env.uv_project_environment.as_deref());
        if let Some(program) = environment_interpreter(&local, &exists) {
            found = accept(program, PythonSource::LocalEnvironment(local), Some(true));
        }
        if found.is_none()
            && let Some(active) = &env.virtual_env
            && let Some(program) = environment_interpreter(active, &exists)
        {
            found = accept(
                program,
                PythonSource::ActiveEnvironment(active.clone()),
                Some(true),
            );
        }
    }

    // Global mode describes the machine, so an interpreter that turns out to
    // be inside a virtual environment (an activated one on PATH, a stale
    // VIRTUAL_ENV, a shim) is passed over without a diagnostic: it is a
    // deliberate choice, not a failure.
    let require_venv = match context {
        PythonContext::Project(_) => None,
        PythonContext::Global => Some(false),
    };
    let names: &[&str] = if cfg!(windows) {
        &["python3.exe", "python.exe"]
    } else {
        &["python3", "python"]
    };
    for name in names {
        for dir in &env.path {
            if found.is_some() {
                break;
            }
            let program = dir.join(name);
            if exists(&program) {
                found = accept(program.clone(), PythonSource::OnPath(program), require_venv);
            }
        }
    }

    detection.interpreter = found;
    detection
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn answer(version: &str, in_venv: bool) -> Result<Probe, String> {
        Ok(Probe {
            implementation: "cpython".to_string(),
            version: Version::from_str(version).map_err(|e| e.to_string())?,
            in_venv,
            free_threaded: false,
        })
    }

    struct Machine {
        probes: HashMap<PathBuf, Result<Probe, String>>,
    }

    impl Machine {
        fn new(entries: &[(&str, Result<Probe, String>)]) -> Self {
            Self {
                probes: entries
                    .iter()
                    .map(|(path, probe)| (PathBuf::from(path), probe.clone()))
                    .collect(),
            }
        }

        fn detect(&self, context: PythonContext<'_>, env: &Environment) -> Detection {
            detect_with(
                context,
                env,
                |path| self.probes.contains_key(path),
                |path| self.probes[path].clone(),
            )
        }
    }

    fn env(virtual_env: Option<&str>, path: &[&str]) -> Environment {
        Environment {
            uv_project_environment: None,
            virtual_env: virtual_env.map(PathBuf::from),
            path: path.iter().map(PathBuf::from).collect(),
        }
    }

    #[test]
    fn uv_member_probes_the_workspace_environment_even_with_a_stale_local_venv() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let root = dir.path().canonicalize().unwrap();
        let member = root.join("member");
        std::fs::create_dir(&member).unwrap();
        std::fs::write(
            root.join("pyproject.toml"),
            "[tool.uv.workspace]\nmembers = ['member']\n",
        )
        .unwrap();
        std::fs::write(
            member.join("pyproject.toml"),
            "[project]\nname = 'member'\n",
        )
        .unwrap();
        for (setting, expected) in [
            (None, root.join(".venv")),
            (Some(PathBuf::from("custom")), root.join("custom")),
            (Some(root.join("absolute")), root.join("absolute")),
        ] {
            let mut environment = env(None, &[]);
            environment.uv_project_environment = setting;
            let detection = detect_with(
                PythonContext::Project(&member),
                &environment,
                |_| true,
                |path| {
                    assert_eq!(path, expected.join("bin/python"));
                    answer("3.12.1", true)
                },
            );
            assert_eq!(
                detection.interpreter.unwrap().source,
                PythonSource::LocalEnvironment(expected)
            );
        }
    }

    #[test]
    fn project_venv_wins_over_the_active_environment() {
        let machine = Machine::new(&[
            ("/work/a/.venv/bin/python", answer("3.12.1", true)),
            ("/work/b/.venv/bin/python", answer("3.11.1", true)),
            ("/usr/bin/python3", answer("3.13.1", false)),
        ]);
        let found = machine
            .detect(
                PythonContext::Project(Path::new("/work/a")),
                &env(Some("/work/b/.venv"), &["/usr/bin"]),
            )
            .interpreter
            .unwrap();
        assert_eq!(
            found.source,
            PythonSource::LocalEnvironment(PathBuf::from("/work/a/.venv"))
        );
        assert_eq!(found.version.to_string(), "3.12.1");
    }

    #[test]
    fn project_path_not_the_working_directory_decides_the_local_venv() {
        // Only /work/b has a .venv; scanning /work/a must not use it.
        let machine = Machine::new(&[
            ("/work/b/.venv/bin/python", answer("3.11.1", true)),
            ("/usr/bin/python3", answer("3.13.1", false)),
        ]);
        let found = machine
            .detect(
                PythonContext::Project(Path::new("/work/a")),
                &env(None, &["/usr/bin"]),
            )
            .interpreter
            .unwrap();
        assert_eq!(
            found.source,
            PythonSource::OnPath(PathBuf::from("/usr/bin/python3"))
        );
    }

    #[test]
    fn active_environment_is_labelled_as_such() {
        let machine = Machine::new(&[("/work/b/.venv/bin/python", answer("3.11.1", true))]);
        let found = machine
            .detect(
                PythonContext::Project(Path::new("/work/a")),
                &env(Some("/work/b/.venv"), &[]),
            )
            .interpreter
            .unwrap();
        assert_eq!(
            found.source,
            PythonSource::ActiveEnvironment(PathBuf::from("/work/b/.venv"))
        );
    }

    #[test]
    fn global_mode_skips_virtual_environments() {
        let machine = Machine::new(&[
            ("/work/a/.venv/bin/python", answer("3.12.1", true)),
            ("/work/a/.venv/bin/python3", answer("3.12.1", true)),
            ("/usr/bin/python3", answer("3.13.1", false)),
        ]);
        let detection = machine.detect(
            PythonContext::Global,
            &env(Some("/work/a/.venv"), &["/work/a/.venv/bin", "/usr/bin"]),
        );
        let found = detection.interpreter.unwrap();
        assert_eq!(
            found.source,
            PythonSource::OnPath(PathBuf::from("/usr/bin/python3"))
        );
        assert!(detection.diagnostics.is_empty());
    }

    #[test]
    fn a_broken_candidate_leaves_a_diagnostic_even_without_an_answer() {
        let machine = Machine::new(&[(
            "/work/a/.venv/bin/python",
            Err("could not run (No such file or directory)".to_string()),
        )]);
        let detection = machine.detect(
            PythonContext::Project(Path::new("/work/a")),
            &env(None, &[]),
        );
        assert!(detection.interpreter.is_none());
        assert_eq!(detection.diagnostics.len(), 1);
        assert!(detection.diagnostics[0].contains("/work/a/.venv/bin/python"));
    }

    #[test]
    fn a_local_venv_that_is_not_a_venv_is_skipped_with_a_reason() {
        let machine = Machine::new(&[
            ("/work/a/.venv/bin/python", answer("3.12.1", false)),
            ("/usr/bin/python3", answer("3.13.1", false)),
        ]);
        let detection = machine.detect(
            PythonContext::Project(Path::new("/work/a")),
            &env(None, &["/usr/bin"]),
        );
        assert_eq!(detection.diagnostics.len(), 1);
        assert_eq!(
            detection.interpreter.unwrap().source,
            PythonSource::OnPath(PathBuf::from("/usr/bin/python3"))
        );
    }

    #[test]
    fn probe_answer_is_the_marked_line() {
        let probe =
            parse_probe("hello from a site hook\npcu-probe cpython 3.14.0rc2 1 0\n").unwrap();
        assert_eq!(probe.implementation, "cpython");
        assert_eq!(probe.version.to_string(), "3.14.0rc2");
        assert!(probe.in_venv);
        assert!(!probe.free_threaded);
        assert!(parse_probe("Python 3.12.1\n").is_err());
    }
}
