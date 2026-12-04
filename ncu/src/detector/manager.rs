//! Which package manager's rules a directory is read by.
//!
//! One decision per directory, used by membership, lock selection and
//! registry selection alike, so no consumer can read a directory as npm's
//! while another reads it as pnpm's. The evidence, strongest first: the lock
//! file's format, Yarn's flavour read from the lock file's own content, the
//! `packageManager` field, and, with neither, `pnpm-workspace.yaml`.
//!
//! When the lock file and `packageManager` name different managers, both
//! are candidates: the lock file's format is known, its authority is not.

use std::fmt;

use crate::parsers::LockfileType;

use super::files::DirFacts;

/// A package manager whose workspace rules ncu models.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Manager {
    Npm,
    Pnpm,
    /// Yarn 1.
    YarnClassic,
    /// Yarn 2 and later.
    YarnBerry,
    Bun,
}

impl Manager {
    /// The lock file format this manager writes.
    pub(super) fn lock_kind(self) -> LockfileType {
        match self {
            Self::Npm => LockfileType::Npm,
            Self::Pnpm => LockfileType::Pnpm,
            Self::YarnClassic | Self::YarnBerry => LockfileType::Yarn,
            Self::Bun => LockfileType::Bun,
        }
    }
}

impl fmt::Display for Manager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Npm => "npm",
            Self::Pnpm => "pnpm",
            Self::YarnClassic => "Yarn Classic",
            Self::YarnBerry => "Yarn Berry",
            Self::Bun => "bun",
        })
    }
}

/// The managers that may have installed from one directory.
#[derive(Debug, Clone)]
pub(super) struct Managers {
    /// Never empty. More than one when the evidence does not settle it.
    pub(super) candidates: Vec<Manager>,
    /// Why there is more than one candidate, when there is.
    pub(super) ambiguity: Option<String>,
    /// Set when the lock file belongs to another manager than the one
    /// `packageManager` names: the lock file is then not proof of anything.
    pub(super) conflict: Option<String>,
    /// No lock file, `packageManager` or `pnpm-workspace.yaml` names a
    /// manager; npm's rules are read as the default, not as evidence.
    guessed: bool,
}

impl Managers {
    fn one(manager: Manager) -> Self {
        Self {
            candidates: vec![manager],
            ambiguity: None,
            conflict: None,
            guessed: false,
        }
    }

    /// The manager whose registry selectors apply, as `packageManager` spells
    /// it: `None` when the evidence names none, or names two that conflict,
    /// and every manager's selectors must be read.
    pub(super) fn registry_manager(&self) -> Option<&'static str> {
        if self.guessed || self.conflict.is_some() {
            return None;
        }
        self.lock_kind().map(kind_name)
    }

    /// The lock file format every candidate writes, unless they disagree.
    pub(super) fn lock_kind(&self) -> Option<LockfileType> {
        let first = self.candidates.first()?.lock_kind();
        self.candidates
            .iter()
            .all(|manager| manager.lock_kind() == first)
            .then_some(first)
    }
}

/// Yarn's two lock file generations, told apart by content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum YarnFlavor {
    Classic,
    Berry,
}

/// Which flavour wrote `content`, from positive evidence only. Berry writes a
/// top-level `__metadata:` block; Classic writes a `# yarn lockfile v1`
/// header. An empty file is neither: Berry tells users to create one to mark
/// a project boundary.
pub(super) fn yarn_flavor(content: &str) -> Option<YarnFlavor> {
    if content.lines().any(|line| line.starts_with("__metadata:")) {
        Some(YarnFlavor::Berry)
    } else if content
        .lines()
        .take_while(|line| line.starts_with('#') || line.trim().is_empty())
        .any(|line| line.trim() == "# yarn lockfile v1")
    {
        Some(YarnFlavor::Classic)
    } else {
        None
    }
}

/// The managers `packageManager` (`name@version`, possibly `+hash`) names.
fn declared(spec: &str) -> Option<Vec<Manager>> {
    let (name, version) = spec.split_once('@')?;
    Some(match name {
        "npm" => vec![Manager::Npm],
        "pnpm" => vec![Manager::Pnpm],
        "bun" => vec![Manager::Bun],
        "yarn" => {
            let major = version
                .split(['.', '+', '-'])
                .next()
                .and_then(|major| major.parse::<u64>().ok());
            match major {
                Some(0 | 1) => vec![Manager::YarnClassic],
                Some(_) => vec![Manager::YarnBerry],
                None => vec![Manager::YarnClassic, Manager::YarnBerry],
            }
        }
        _ => return None,
    })
}

/// Decide the managers for `facts`' directory. A directory whose lock files
/// are ambiguous is answered by the lock reader, not here; it is read as if
/// it held none.
pub(super) fn resolve(facts: &DirFacts) -> Managers {
    let manifest = facts.package_json().as_ref().ok().and_then(Option::as_ref);
    let spec = manifest.and_then(|manifest| manifest.get("packageManager")?.as_str());
    let named = spec.and_then(declared);
    let lock = facts.root_lock().ok().flatten();

    let Some((path, kind)) = lock else {
        return match named {
            Some(candidates) => from_candidates(candidates, None),
            None if facts.pnpm().present => Managers::one(Manager::Pnpm),
            None => Managers {
                guessed: true,
                ..Managers::one(Manager::Npm)
            },
        };
    };

    let lock_name = path
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    let (from_lock, flavor_unknown) = match kind {
        LockfileType::Npm => (vec![Manager::Npm], false),
        LockfileType::Pnpm => (vec![Manager::Pnpm], false),
        LockfileType::Bun => (vec![Manager::Bun], false),
        LockfileType::Yarn => match facts.yarn_flavor() {
            Some(YarnFlavor::Berry) => (vec![Manager::YarnBerry], false),
            Some(YarnFlavor::Classic) => (vec![Manager::YarnClassic], false),
            None => (vec![Manager::YarnClassic, Manager::YarnBerry], true),
        },
    };

    let Some(named) = named else {
        let ambiguity = flavor_unknown.then(|| {
            format!("{lock_name} does not show whether Yarn Classic or Yarn Berry wrote it")
        });
        return from_candidates(from_lock, ambiguity);
    };
    let common: Vec<Manager> = from_lock
        .iter()
        .copied()
        .filter(|manager| named.contains(manager))
        .collect();
    if !common.is_empty() {
        let ambiguity = (common.len() > 1).then(|| {
            format!("neither {lock_name} nor `packageManager` shows whether Yarn Classic or Yarn Berry is used")
        });
        return from_candidates(common, ambiguity);
    }
    let mut candidates = from_lock;
    for manager in named {
        if !candidates.contains(&manager) {
            candidates.push(manager);
        }
    }
    let message = format!(
        "{} is {}'s lock file, but package.json `packageManager` names {}",
        facts.dir().join(&lock_name).display(),
        kind_name(kind),
        spec.unwrap_or_default()
    );
    Managers {
        candidates,
        ambiguity: Some(message.clone()),
        conflict: Some(message),
        guessed: false,
    }
}

fn from_candidates(candidates: Vec<Manager>, ambiguity: Option<String>) -> Managers {
    let ambiguity = ambiguity.or_else(|| {
        (candidates.len() > 1).then(|| {
            "`packageManager` does not show whether Yarn Classic or Yarn Berry is used".to_string()
        })
    });
    Managers {
        candidates,
        ambiguity,
        conflict: None,
        guessed: false,
    }
}

/// The manager name a lock format belongs to, as `packageManager` spells it.
pub(super) fn kind_name(kind: LockfileType) -> &'static str {
    match kind {
        LockfileType::Npm => "npm",
        LockfileType::Pnpm => "pnpm",
        LockfileType::Yarn => "yarn",
        LockfileType::Bun => "bun",
    }
}
