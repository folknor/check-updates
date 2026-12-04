//! Which manifests to check, and which lock file answers for them.
//!
//! Three questions that must stay separate, because each has its own failure
//! mode when it is answered from the other two:
//!
//! - **Membership** (`membership`): which directories are workspace members.
//!   That is the package manager's rule, not a union of every file that could
//!   declare members: pnpm reads `pnpm-workspace.yaml` and ignores
//!   `package.json` `workspaces`; npm, yarn and bun read `package.json`
//!   `workspaces`. The manager is identified by the lock file sitting next to
//!   the declaration. One predicate answers it, whether the run starts at the
//!   root or at the member.
//! - **Ownership** (`governor`): which lock file governs a project. A project
//!   claimed by an ancestor workspace is governed by that workspace's lock
//!   file, never by a stray lock file of its own (npm and yarn ignore those),
//!   except where pnpm is explicitly told to keep per-project lock files.
//! - **Eligibility** (`lock`): whether the governing lock file may be read at
//!   all (`lockfile: false` makes pnpm ignore one that is still on disk).
//!
//! Every directory's configuration is read once per run (`files`), so every
//! member asking about the same ancestor gets the same answer.
//!
//! A missing importer inside the governing lock file is answered by the lock
//! file lookup as "no importer", not by switching to some other lock file.

mod files;
mod lock;
mod membership;
mod registry;
#[cfg(test)]
mod tests;

use anyhow::Result;
use check_updates_core::installed::UnknownReason;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::parsers::{LockContext, LockfileType};

use files::{DirFacts, Dirs};
use membership::Claim;

pub use lock::importer_key;
pub use registry::RegistryConfig;

/// Detected package.json file
#[derive(Debug, Clone)]
pub struct DetectedFile {
    pub path: PathBuf,
}

/// The lock file a run resolves installed versions from.
#[derive(Debug, Clone)]
pub enum LockfileState {
    /// Read this file; importer keys are relative to `dir`.
    Found {
        path: PathBuf,
        kind: LockfileType,
        dir: PathBuf,
    },
    /// No lock governs the project, with the result of checking for redirection.
    Unlocked(Result<(), UnknownReason>),
    /// A lock file situation ncu cannot resolve safely; every dependency's
    /// installed version is unknown, for this reason.
    Unknown(String),
}

/// Everything a project-mode run needs to know about where it is.
#[derive(Debug, Clone)]
pub struct Workspace {
    /// Manifests to check, each with its own governing context. Ownership is
    /// decided per manifest: nested workspaces mean the members found from
    /// one root need not all be governed by it.
    pub manifests: Vec<ManifestContext>,
    /// Things the user should be told about how the run was set up.
    pub diagnostics: Vec<String>,
}

/// One manifest and how its installed versions are to be read.
#[derive(Debug, Clone)]
pub struct ManifestContext {
    /// The manifest, in the spelling the user's path produced.
    pub file: DetectedFile,
    pub lockfile: LockfileState,
    pub lock_context: LockContext,
    pub registries: RegistryConfig,
}

/// Who governs a project directory.
enum Governor {
    /// This directory is its own root.
    Itself,
    /// A claiming ancestor workspace root.
    Ancestor(PathBuf),
    /// Whether an ancestor claims the project - and so which lock file governs
    /// it - is unknown: its workspace configuration could not be read, or
    /// holds a pattern ncu cannot evaluate.
    Unknowable(String),
}

/// The nearest claiming ancestor that holds a lock file governs `project`;
/// failing that, the nearest claiming ancestor at all. A rejection does not
/// end the search, and neither does a lock-less nested workspace: an
/// intermediate declaration must not hide the workspace above it that
/// actually installed this project.
fn governor(dirs: &mut Dirs, project: &Path, diagnostics: &mut Vec<String>) -> Governor {
    let mut nearest_claim = None;
    for ancestor in project.ancestors().skip(1) {
        let facts = dirs.at(ancestor);
        let read = facts.membership();
        diagnostics.extend(read.notes.iter().cloned());
        let claim = match &read.result {
            Err(reason) => return Governor::Unknowable(reason.clone()),
            Ok(None) => Claim::NotMember,
            Ok(Some(membership)) => membership.claim(ancestor, project),
        };
        match claim {
            Claim::Unknown(reason) => return Governor::Unknowable(reason),
            Claim::NotMember => {}
            Claim::Member => {
                if matches!(facts.root_lock(), Ok(Some(_))) {
                    return Governor::Ancestor(ancestor.to_path_buf());
                }
                if nearest_claim.is_none() {
                    nearest_claim = Some(ancestor.to_path_buf());
                }
            }
        }
    }
    nearest_claim.map_or(Governor::Itself, Governor::Ancestor)
}

/// The full context for the manifest in `dir`, given who governs it.
fn manifest_context(
    dirs: &mut Dirs,
    file: DetectedFile,
    dir: &Path,
    governor: &Governor,
    diagnostics: &mut Vec<String>,
) -> ManifestContext {
    let root = match governor {
        Governor::Itself => dir.to_path_buf(),
        Governor::Ancestor(root) => root.clone(),
        Governor::Unknowable(reason) => {
            return ManifestContext {
                file,
                lockfile: LockfileState::Unknown(reason.clone()),
                lock_context: LockContext::default(),
                registries: RegistryConfig::uncertain(),
            };
        }
    };
    let root = dirs.at(&root);
    let project = dirs.at(dir);
    let root_manifest = root.package_json();
    let manifest = root_manifest.as_ref().ok().and_then(Option::as_ref);
    let lock_context = lock::lock_context(&root, manifest);
    // Yarn applies the default protocol to bare semver ranges before resolution.
    let yarn_redirect = lock_context
        .yarn_default_protocol
        .as_deref()
        .filter(|_| matches!(registry::declared_manager(manifest), None | Some("yarn")));
    let unlocked = || {
        // pnpm runs a member's own hooks before the root's, so both count.
        let reason = root_manifest
            .as_ref()
            .err()
            .cloned()
            .or_else(|| lock::resolution_altered(&root, manifest))
            .or_else(|| project.pnpmfile().map(str::to_string))
            .or_else(|| lock_context.yarn_config_error.clone())
            .or_else(|| {
                yarn_redirect
                    .map(|protocol| format!(".yarnrc.yml sets `defaultProtocol` to {protocol:?}"))
            });
        LockfileState::Unlocked(reason.map_or(Ok(()), |reason| {
            Err(UnknownReason::Redirected(format!(
                "no lock file, and {reason}, so the declared range is not proof of what is installed"
            )))
        }))
    };
    let lockfile = lock::select_lockfile(&root, &project, diagnostics, unlocked);
    let lockfile = match (lockfile, root_manifest) {
        (
            LockfileState::Found {
                kind: LockfileType::Yarn,
                ..
            },
            Err(error),
        ) => LockfileState::Unknown(error.clone()),
        (state, _) => state,
    };
    let mut registries = RegistryConfig::read(&root, manifest, &lockfile);
    if matches!(lockfile, LockfileState::Unlocked(_)) && yarn_redirect.is_some() {
        registries.yarn_redirects_bare_ranges = true;
    }
    ManifestContext {
        file,
        lockfile,
        lock_context,
        registries,
    }
}

/// Detects package.json files in a project, including workspace members
pub struct ProjectDetector {
    project_path: PathBuf,
}

impl ProjectDetector {
    pub fn new(project_path: PathBuf) -> Self {
        Self { project_path }
    }

    /// Full context: manifests, the governing lock file, and how to read it.
    ///
    /// Membership and ownership are decided on the absolute project path;
    /// the user's spelling of it only survives into the reported paths.
    pub fn workspace(&self) -> Result<Workspace> {
        let mut dirs = Dirs::default();
        let mut diagnostics = Vec::new();
        let project = std::path::absolute(&self.project_path)?;

        let project_governor = governor(&mut dirs, &project, &mut diagnostics);

        let files = match &project_governor {
            // A member is checked on its own; its workspace's other members
            // were not asked about.
            Governor::Ancestor(_) | Governor::Unknowable(_) => {
                let manifest = self.project_path.join("package.json");
                if manifest.exists() {
                    vec![DetectedFile { path: manifest }]
                } else {
                    Vec::new()
                }
            }
            Governor::Itself => self.manifests(&dirs.at(&project), &mut diagnostics),
        };

        let mut manifests = Vec::with_capacity(files.len());
        for file in files {
            let dir = file
                .path
                .parent()
                .map(std::path::absolute)
                .transpose()?
                .unwrap_or_else(|| project.clone());
            let context = if dir == project {
                manifest_context(&mut dirs, file, &dir, &project_governor, &mut diagnostics)
            } else {
                let member_governor = governor(&mut dirs, &dir, &mut diagnostics);
                manifest_context(&mut dirs, file, &dir, &member_governor, &mut diagnostics)
            };
            manifests.push(context);
        }

        let mut seen = HashSet::new();
        diagnostics.retain(|d| seen.insert(d.clone()));

        Ok(Workspace {
            manifests,
            diagnostics,
        })
    }

    /// The root manifest, then the members its workspace declares.
    fn manifests(&self, root: &DirFacts, diagnostics: &mut Vec<String>) -> Vec<DetectedFile> {
        let mut detected = Vec::new();

        let package_json = self.project_path.join("package.json");
        if !package_json.exists() {
            return detected;
        }

        // Several patterns, or a symlinked alias, can discover the same
        // manifest under several paths. Report each canonical file once.
        let mut seen = HashSet::new();
        seen.insert(normalize(&package_json));
        detected.push(DetectedFile {
            path: package_json.clone(),
        });

        let read = root.membership();
        diagnostics.extend(read.notes.iter().cloned());
        let membership = match &read.result {
            Ok(Some(membership)) => membership,
            Ok(None) => return detected,
            Err(reason) => {
                diagnostics.push(format!("{reason}; its workspace members were not checked"));
                return detected;
            }
        };
        for relative in membership.discover(root.dir(), diagnostics) {
            let path = self.project_path.join(relative).join("package.json");
            if seen.insert(normalize(&path)) {
                detected.push(DetectedFile { path });
            }
        }
        detected
    }
}

/// Canonical form of `path`, for identity comparisons only. Falls back to the
/// path as given when it cannot be canonicalized (broken symlink, races), which
/// is safe: two spellings that both fail to canonicalize simply stay distinct.
///
/// The canonical form is deliberately *not* what gets stored in `DetectedFile`.
/// `Dependency::source_file` preserves the path shown in reports. The parser
/// records the canonical path separately for declaration identity and writes.
fn normalize(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}
