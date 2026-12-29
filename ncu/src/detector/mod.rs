//! Which manifests to check, and which lock file answers for them.
//!
//! Three questions that must stay separate, because each has its own failure
//! mode when it is answered from the other two:
//!
//! - **Membership** (`membership`): which directories are workspace members.
//!   That is the package manager's rule, not a union of every file that could
//!   declare members: pnpm reads `pnpm-workspace.yaml` and ignores
//!   `package.json` `workspaces`; npm, Yarn and bun read `package.json`
//!   `workspaces`, each with its own pattern rules. Which manager's rules
//!   apply is decided once per directory (`manager`); when the evidence leaves
//!   it open, every candidate's rules must agree. One predicate answers it,
//!   whether the run starts at the root or at the member.
//! - **Ownership** (the `governor` function): which workspace governs a
//!   project. A nested pnpm workspace starts its own search. Yarn Classic
//!   stops at the nearest workspace declaration. A member's own lock file
//!   alone is insufficient evidence of a separate npm workspace.
//! - **Eligibility** (`lock`): whether the governing lock file may be read at
//!   all (disabled locking can leave an obsolete lock file on disk).
//!   Decided together with ownership: a claiming ancestor's lock decision,
//!   not the mere presence of a lock file, is what stops the search.
//!
//! Every directory's configuration is read once per run (`files`), so every
//! member asking about the same ancestor gets the same answer.
//!
//! A missing importer inside the governing lock file is answered by the lock
//! file lookup as "no importer", not by switching to some other lock file.

mod files;
mod lock;
mod manager;
mod membership;
mod npmrc;
mod registry;
#[cfg(test)]
mod tests;

use anyhow::Result;
use check_updates_core::installed::UnknownReason;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::parsers::{LockContext, LockfileType};

use files::{DirFacts, Dirs};
use lock::LockDecision;
use manager::Manager;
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
    /// A claiming ancestor workspace root, with its lock decision for the
    /// project.
    Ancestor(PathBuf, LockDecision),
    /// Whether an ancestor claims the project - and so which lock file governs
    /// it - is unknown: its workspace configuration could not be read, or
    /// holds a pattern ncu cannot evaluate.
    Unknowable(String, RegistryConfig),
}

/// Both the root walk and direct member lookup skip manifests these
/// managers omit from their workspace maps. Leave unreadable manifests
/// visible for the parser to diagnose.
fn skipped_member(root: &DirFacts, member: &DirFacts) -> Option<&'static str> {
    let candidates = root.managers().candidates.as_slice();
    if !matches!(candidates, [Manager::Bun] | [Manager::YarnClassic]) {
        return None;
    }
    let manifest = member.package_json().as_ref().ok()?.as_ref()?;
    let missing = |field: &str| {
        manifest
            .get(field)
            .and_then(serde_json::Value::as_str)
            .is_none_or(str::is_empty)
    };
    if missing("name") {
        Some("missing workspace name")
    } else if candidates == [Manager::YarnClassic] && missing("version") {
        Some("missing workspace version")
    } else {
        None
    }
}

/// The nearest claiming ancestor whose lock decision for `project` is
/// evidence - a lock file to read, an unresolvable lock situation, or
/// configuration that says no lock records the project - governs it; failing
/// that, the nearest claiming ancestor at all. Manager-specific boundaries
/// below keep an outer workspace from taking over a nested project.
fn governor(dirs: &mut Dirs, project: &Path, diagnostics: &mut Vec<String>) -> Governor {
    let project_facts = dirs.at(project);
    // pnpm finds the nearest pnpm-workspace.yaml starting at cwd itself.
    // A nested root governs itself even when an outer glob names it.
    let pnpm_root =
        |facts: &DirFacts| facts.pnpm().present && facts.managers().candidates == [Manager::Pnpm];
    if pnpm_root(&project_facts) {
        return Governor::Itself;
    }
    // Classic's findWorkspaceRoot stops on the first workspaces declaration
    // even if its patterns reject the target. An intermediate package with
    // no lock may be the declaration that blocks an outer Classic lock.
    let declares = |facts: &DirFacts| {
        facts
            .package_json()
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .and_then(|manifest| manifest.get("workspaces"))
            .is_some_and(|value| value.is_array() || value.get("packages").is_some())
    };
    let mut saw_workspaces = declares(&project_facts);
    let mut nearest_claim = None;
    let mut uncertain: Option<(String, RegistryConfig)> = None;
    for ancestor in project.ancestors().skip(1) {
        let facts = dirs.at(ancestor);
        let classic = facts.managers().candidates == [Manager::YarnClassic];
        if classic && saw_workspaces {
            break;
        }
        let declaration = declares(&facts);
        saw_workspaces |= declaration;
        let boundary = pnpm_root(&facts) || (classic && declaration);
        let read = facts.membership();
        diagnostics.extend(read.notes.iter().cloned());
        let claim = match &read.result {
            Err(reason) => {
                return Governor::Unknowable(reason.clone(), RegistryConfig::uncertain());
            }
            Ok(None) => Claim::NotMember,
            Ok(Some(_)) if skipped_member(&facts, &project_facts).is_some() => Claim::NotMember,
            Ok(Some(membership)) => membership.claim(ancestor, project),
        };
        match claim {
            Claim::Unknown(reason) => {
                // Consider this root and keep walking for the owner that
                // would apply if this pattern did not match.
                let selectors = possible_registries(&facts);
                if let Some((_, previous)) = &mut uncertain {
                    previous.reconcile(&selectors);
                } else {
                    uncertain = Some((reason, selectors));
                }
            }
            Claim::NotMember => {}
            Claim::Member => match lock::decide(&facts, &project_facts, diagnostics) {
                LockDecision::NoEvidence => {
                    if nearest_claim.is_none() {
                        nearest_claim = Some((facts, LockDecision::NoEvidence));
                    }
                }
                decision => {
                    nearest_claim = Some((facts, decision));
                    break;
                }
            },
        }
        if boundary {
            break;
        }
    }
    if let Some((reason, mut selectors)) = uncertain {
        let fallback = nearest_claim
            .as_ref()
            .map_or(&project_facts, |(facts, _)| facts);
        selectors.reconcile(&possible_registries(fallback));
        return Governor::Unknowable(reason, selectors);
    }
    nearest_claim.map_or(Governor::Itself, |(root, decision)| {
        Governor::Ancestor(root.dir().to_path_buf(), decision)
    })
}

/// The lock is unknown, so a possible Yarn redirect must also prevent
/// looking up a bare range on the public registry.
fn possible_registries(root: &DirFacts) -> RegistryConfig {
    let mut selectors = RegistryConfig::for_root(root);
    let manifest = root.package_json().as_ref().ok().and_then(Option::as_ref);
    if matches!(root.managers().registry_manager(), None | Some("yarn"))
        && lock::lock_context(root, manifest)
            .yarn_default_protocol
            .is_some()
    {
        selectors.yarn_redirects_bare_ranges = true;
    }
    selectors
}

/// The full context for the manifest in `dir`, given who governs it.
fn manifest_context(
    dirs: &mut Dirs,
    file: DetectedFile,
    dir: &Path,
    governor: &Governor,
    diagnostics: &mut Vec<String>,
) -> ManifestContext {
    let project = dirs.at(dir);
    let (root, decision) = match governor {
        Governor::Itself => {
            let decision = lock::decide(&project, &project, diagnostics);
            (std::rc::Rc::clone(&project), decision)
        }
        Governor::Ancestor(root, decision) => (dirs.at(root), decision.clone()),
        Governor::Unknowable(reason, selectors) => {
            return ManifestContext {
                file,
                lockfile: LockfileState::Unknown(reason.clone()),
                lock_context: LockContext::default(),
                registries: selectors.clone(),
            };
        }
    };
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
    let lockfile = match decision {
        LockDecision::Found { path, kind, dir } => LockfileState::Found { path, kind, dir },
        LockDecision::Unknown(reason) => LockfileState::Unknown(reason),
        LockDecision::Unlocked | LockDecision::NoEvidence => unlocked(),
    };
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
    // The manager is the root's one decision, not inferred from the lock
    // state, which can be unknown for reasons that say nothing about it.
    let mut registries = RegistryConfig::for_root(&root);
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

        let (files, spellings) = match &project_governor {
            // A member is checked on its own; its workspace's other members
            // were not asked about.
            Governor::Ancestor(..) | Governor::Unknowable(..) => {
                let manifest = self.project_path.join("package.json");
                let files = if manifest.exists() {
                    vec![DetectedFile { path: manifest }]
                } else {
                    Vec::new()
                };
                (files, HashMap::new())
            }
            Governor::Itself => self.manifests(&dirs.at(&project), &mut dirs, &mut diagnostics),
        };

        let mut manifests = Vec::with_capacity(files.len());
        let mut context_of = |file: DetectedFile, diagnostics: &mut Vec<String>| {
            let dir = file
                .path
                .parent()
                .map(std::path::absolute)
                .transpose()?
                .unwrap_or_else(|| project.clone());
            anyhow::Ok(if dir == project {
                manifest_context(&mut dirs, file, &dir, &project_governor, diagnostics)
            } else {
                let member_governor = governor(&mut dirs, &dir, diagnostics);
                manifest_context(&mut dirs, file, &dir, &member_governor, diagnostics)
            })
        };
        for file in files {
            let several = spellings.get(&file.path).cloned();
            let mut context = context_of(file, &mut diagnostics)?;
            // Each spelling has its own ancestors, so its own governor. The
            // declared floor stands only when every spelling permits it; a
            // lock file read through any of them makes the spelling matter.
            let floor = |state: &LockfileState| matches!(state, LockfileState::Unlocked(Ok(())));
            let mut every_floor = floor(&context.lockfile);
            for other in several.iter().flatten().skip(1) {
                let other = context_of(
                    DetectedFile {
                        path: other.clone(),
                    },
                    &mut diagnostics,
                )?;
                every_floor &= floor(&other.lockfile);
                context.registries.reconcile(&other.registries);
            }
            let already_unsure = matches!(
                context.lockfile,
                LockfileState::Unknown(_) | LockfileState::Unlocked(Err(_))
            );
            if let Some(paths) = several
                && !every_floor
                && !already_unsure
            {
                let paths: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
                context.lockfile = LockfileState::Unknown(format!(
                    "this manifest is a workspace member under several paths ({}), which a \
                     lock file records as separate workspaces or rejects as duplicates, so \
                     which one this declaration resolved through is unclear",
                    paths.join(", ")
                ));
            }
            manifests.push(context);
        }

        let mut seen = HashSet::new();
        diagnostics.retain(|d| seen.insert(d.clone()));

        Ok(Workspace {
            manifests,
            diagnostics,
        })
    }

    /// The root manifest, then the members its workspace declares, with the
    /// manifests found under more than one path (each kept path, mapped to
    /// every path it was found under).
    fn manifests(
        &self,
        root: &DirFacts,
        dirs: &mut Dirs,
        diagnostics: &mut Vec<String>,
    ) -> (Vec<DetectedFile>, HashMap<PathBuf, Vec<PathBuf>>) {
        let mut detected = Vec::new();

        let package_json = self.project_path.join("package.json");
        if !package_json.exists() {
            return (detected, HashMap::new());
        }

        // Several patterns, or a symlinked alias, can discover the same
        // manifest under several paths. Report each canonical file once, under
        // the first path discovery order gives. Every lock writer records a
        // member under the path its glob produced, so distinct spellings are
        // distinct importers (or an install-time duplicate-name error): no
        // spelling is the right one, and the caller withholds the lock.
        let mut seen: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
        seen.insert(normalize(&package_json), vec![package_json.clone()]);
        detected.push(DetectedFile {
            path: package_json.clone(),
        });

        let read = root.membership();
        diagnostics.extend(read.notes.iter().cloned());
        let membership = match &read.result {
            Ok(Some(membership)) => membership,
            Ok(None) => return (detected, HashMap::new()),
            Err(reason) => {
                diagnostics.push(format!("{reason}; its workspace members were not checked"));
                return (detected, HashMap::new());
            }
        };
        for relative in membership.discover(root.dir(), diagnostics) {
            let member = dirs.at(&root.dir().join(&relative));
            if let Some(reason) = skipped_member(root, &member) {
                diagnostics.push(format!("{} skipped: {reason}", member.dir().display()));
                continue;
            }
            let path = self.project_path.join(relative).join("package.json");
            let paths = seen.entry(normalize(&path)).or_default();
            if paths.is_empty() {
                detected.push(DetectedFile { path: path.clone() });
            }
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
        let several = seen
            .into_values()
            .filter(|paths| paths.len() > 1)
            .map(|paths| (paths[0].clone(), paths))
            .collect();
        (detected, several)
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
