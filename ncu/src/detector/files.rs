//! What each directory declares, read once per run.
//!
//! Every configuration file the detector consults - `package.json`,
//! `pnpm-workspace.yaml`, `.npmrc`, `.yarnrc`, `.yarnrc.yml`, `bunfig.toml`,
//! the lock files and pnpm hook files - is read lazily, at most once per
//! directory and run, and every consumer (membership, lock selection, the lock
//! context, override detection, registry selectors) reads that one result. A
//! directory therefore gives one answer per run, however many members ask
//! about it, and a failure to read a file is remembered like a success.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::parsers::LockfileType;

use super::manager::{self, Managers, YarnFlavor};
use super::membership::{self, MembershipRead};
use super::npmrc::Npmrc;

/// Per-run cache of [`DirFacts`], keyed by absolute directory.
#[derive(Default)]
pub(super) struct Dirs {
    facts: HashMap<PathBuf, Rc<DirFacts>>,
}

impl Dirs {
    pub(super) fn at(&mut self, dir: &Path) -> Rc<DirFacts> {
        Rc::clone(
            self.facts
                .entry(dir.to_path_buf())
                .or_insert_with(|| Rc::new(DirFacts::new(dir))),
        )
    }
}

/// The configuration one directory holds, each file read on first use.
pub(super) struct DirFacts {
    dir: PathBuf,
    locks: OnceCell<Result<Vec<(PathBuf, LockfileType)>, String>>,
    yarn_flavor: OnceCell<Option<YarnFlavor>>,
    managers: OnceCell<Managers>,
    package_json: OnceCell<Result<Option<serde_json::Value>, String>>,
    pnpm: OnceCell<PnpmConfig>,
    npmrc: OnceCell<Result<Npmrc, String>>,
    yarnrc: OnceCell<Result<Option<String>, String>>,
    yarnrc_yml: OnceCell<(bool, Result<Option<serde_yaml::Value>, String>)>,
    bunfig: OnceCell<Result<Option<toml::Table>, String>>,
    pnpmfile: OnceCell<Option<String>>,
    membership: OnceCell<MembershipRead>,
}

impl DirFacts {
    pub(super) fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
            locks: OnceCell::new(),
            yarn_flavor: OnceCell::new(),
            managers: OnceCell::new(),
            package_json: OnceCell::new(),
            pnpm: OnceCell::new(),
            npmrc: OnceCell::new(),
            yarnrc: OnceCell::new(),
            yarnrc_yml: OnceCell::new(),
            bunfig: OnceCell::new(),
            pnpmfile: OnceCell::new(),
            membership: OnceCell::new(),
        }
    }

    pub(super) fn dir(&self) -> &Path {
        &self.dir
    }

    /// The lock files present. `bun.lock` and `bun.lockb` are one format; the
    /// text file is preferred. A lock path that cannot be inspected is an
    /// error, never an absence: an absent lock lets ownership pass to an
    /// outer workspace.
    pub(super) fn locks(&self) -> Result<&[(PathBuf, LockfileType)], String> {
        self.locks
            .get_or_init(|| {
                let mut found: Vec<(PathBuf, LockfileType)> = Vec::new();
                for (name, kind) in LockfileType::FILES {
                    let path = self.dir.join(name);
                    match std::fs::metadata(&path) {
                        Ok(metadata) => {
                            if metadata.is_file() && !found.iter().any(|(_, k)| *k == kind) {
                                found.push((path, kind));
                            }
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => {
                            return Err(format!(
                                "{} could not be inspected: {error}",
                                path.display()
                            ));
                        }
                    }
                }
                Ok(found)
            })
            .as_ref()
            .map(Vec::as_slice)
            .map_err(Clone::clone)
    }

    /// The lock candidates identify one manager, or leave ownership ambiguous.
    pub(super) fn root_lock(&self) -> Result<Option<(PathBuf, LockfileType)>, String> {
        let locks = self.locks()?;
        if locks.len() <= 1 {
            return Ok(locks.first().cloned());
        }
        // Bun can export a Yarn v1 lock alongside its own in one install.
        // Require both the configured export and its expected format.
        if locks.len() == 2
            && let Some(bun) = locks.iter().find(|(_, kind)| *kind == LockfileType::Bun)
            && locks.iter().any(|(_, kind)| *kind == LockfileType::Yarn)
            && self.yarn_flavor() == Some(YarnFlavor::Classic)
            && self
                .bunfig()
                .as_ref()
                .ok()
                .and_then(Option::as_ref)
                .and_then(|config| {
                    config
                        .get("install")?
                        .get("lockfile")?
                        .get("print")?
                        .as_str()
                })
                == Some("yarn")
        {
            return Ok(Some(bun.clone()));
        }
        let names: Vec<_> = locks
            .iter()
            .filter_map(|(path, _)| path.file_name().map(|name| name.to_string_lossy()))
            .collect();
        Err(format!(
            "{} holds lock files of several package managers ({})",
            self.dir.display(),
            names.join(", ")
        ))
    }

    /// Whether this directory holds a lock file of `kind`, whatever else it holds.
    /// Only the paths of `kind` are probed, so a broken path of another
    /// manager does not make this one's answer unknown.
    pub(super) fn has_lock(&self, kind: LockfileType) -> Result<Option<PathBuf>, String> {
        for (name, k) in LockfileType::FILES {
            if k != kind {
                continue;
            }
            let path = self.dir.join(name);
            match std::fs::metadata(&path) {
                Ok(metadata) if metadata.is_file() => return Ok(Some(path)),
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!(
                        "{} could not be inspected: {error}",
                        path.display()
                    ));
                }
            }
        }
        Ok(None)
    }

    /// Which Yarn generation wrote the `yarn.lock` here, when its content
    /// shows it. Unreadable or unrecognised content shows nothing.
    pub(super) fn yarn_flavor(&self) -> Option<YarnFlavor> {
        *self.yarn_flavor.get_or_init(|| {
            let path = self.has_lock(LockfileType::Yarn).ok().flatten()?;
            let content = std::fs::read_to_string(path).ok()?;
            manager::yarn_flavor(&content)
        })
    }

    /// The package managers whose rules this directory is read by.
    pub(super) fn managers(&self) -> &Managers {
        self.managers.get_or_init(|| manager::resolve(self))
    }

    pub(super) fn package_json(&self) -> &Result<Option<serde_json::Value>, String> {
        self.package_json.get_or_init(|| {
            let path = self.dir.join("package.json");
            read_optional_config(&path)?
                .map(|content| {
                    serde_json::from_str(&content)
                        .map_err(|error| format!("{} could not be read: {error}", path.display()))
                })
                .transpose()
        })
    }

    pub(super) fn pnpm(&self) -> &PnpmConfig {
        self.pnpm.get_or_init(|| PnpmConfig::read(&self.dir))
    }

    pub(super) fn npmrc(&self) -> &Result<Npmrc, String> {
        self.npmrc.get_or_init(|| {
            Ok(read_optional_config(&self.dir.join(".npmrc"))?
                .map(|content| Npmrc::parse(&content))
                .unwrap_or_default())
        })
    }

    pub(super) fn yarnrc(&self) -> &Result<Option<String>, String> {
        self.yarnrc
            .get_or_init(|| read_optional_config(&self.dir.join(".yarnrc")))
    }

    pub(super) fn yarnrc_yml(&self) -> &Result<Option<serde_yaml::Value>, String> {
        &self.yarnrc_yml_read().1
    }

    /// Whether `.yarnrc.yml` resolves to something, and its parse, observed
    /// together once.
    fn yarnrc_yml_read(&self) -> &(bool, Result<Option<serde_yaml::Value>, String>) {
        self.yarnrc_yml.get_or_init(|| {
            let path = self.dir.join(".yarnrc.yml");
            let exists = path.exists();
            let parsed = read_optional_config(&path).and_then(|content| {
                content
                    .map(|content| {
                        serde_yaml::from_str(&content).map_err(|error| {
                            format!("{} could not be read: {error}", path.display())
                        })
                    })
                    .transpose()
            });
            (exists, parsed)
        })
    }

    pub(super) fn bunfig(&self) -> &Result<Option<toml::Table>, String> {
        self.bunfig.get_or_init(|| {
            let path = self.dir.join("bunfig.toml");
            read_optional_config(&path)?
                .map(|content| {
                    toml::from_str(&content)
                        .map_err(|error| format!("{} could not be read: {error}", path.display()))
                })
                .transpose()
        })
    }

    /// `.yarnrc.yml`, as the lock context reads it: a dangling symlink there
    /// is absent, where registry selection counts it as unreadable.
    pub(super) fn yarnrc_yml_for_lock(&self) -> Result<Option<&serde_yaml::Value>, String> {
        let (exists, parsed) = self.yarnrc_yml_read();
        if !exists {
            return Ok(None);
        }
        parsed.as_ref().map(Option::as_ref).map_err(Clone::clone)
    }

    /// A pnpm hooks file here, which can rewrite what gets installed.
    pub(super) fn pnpmfile(&self) -> Option<&str> {
        self.pnpmfile
            .get_or_init(|| {
                [".pnpmfile.cjs", ".pnpmfile.mjs"]
                    .into_iter()
                    .map(|hook| self.dir.join(hook))
                    .find(|hook| hook.is_file())
                    .map(|hook| format!("{} can rewrite resolution", hook.display()))
            })
            .as_deref()
    }

    /// The workspace membership declared here, read by the rule of the
    /// package manager whose lock file sits here.
    pub(super) fn membership(&self) -> &MembershipRead {
        self.membership.get_or_init(|| membership::read(self))
    }
}

/// `pnpm-workspace.yaml`, parsed once.
///
/// A file that exists but cannot be read or parsed is recorded as `error`,
/// not treated as absent: it may hold the membership, overrides or lock-file
/// settings that decide how installed versions are read, and pnpm refusing to
/// run on it now says nothing about what it installed before.
pub(super) struct PnpmConfig {
    /// A regular file of that name is here, which without a lock file is
    /// what marks the directory as pnpm's.
    pub(super) present: bool,
    value: Option<serde_yaml::Value>,
    pub(super) error: Option<String>,
}

impl PnpmConfig {
    fn read(dir: &Path) -> Self {
        let path = dir.join("pnpm-workspace.yaml");
        let present = path.is_file();
        if !path.exists() {
            return Self {
                present,
                value: None,
                error: None,
            };
        }
        let parsed = std::fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|c| serde_yaml::from_str::<serde_yaml::Value>(&c).map_err(|e| e.to_string()));
        match parsed {
            Ok(value) => Self {
                present,
                value: Some(value),
                error: None,
            },
            Err(e) => Self {
                present,
                value: None,
                error: Some(format!("{} could not be read: {e}", path.display())),
            },
        }
    }

    pub(super) fn get(&self, key: &str) -> Option<&serde_yaml::Value> {
        self.value.as_ref()?.get(key)
    }

    pub(super) fn flag(&self, key: &str) -> Option<bool> {
        self.get(key)?.as_bool()
    }
}

fn read_optional_config(path: &Path) -> Result<Option<String>, String> {
    use std::io::ErrorKind;

    match std::fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        // A dangling symlink is still a configuration entry.
        Err(error)
            if error.kind() == ErrorKind::NotFound
                && std::fs::symlink_metadata(path)
                    .is_err_and(|error| error.kind() == ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(error) => Err(format!("{} could not be read: {error}", path.display())),
    }
}
