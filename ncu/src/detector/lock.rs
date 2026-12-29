//! Which lock file answers for a manifest, how to address the manifest inside
//! it, and what can redirect resolution when there is none.

use std::path::{Component, Path, PathBuf};

use crate::parsers::{LockContext, LockfileType};

use super::files::DirFacts;
use super::membership::slash_path;

/// What a workspace root says about the lock file of one project under it.
/// Lock presence and lock eligibility are one decision, so ownership and
/// selection can never disagree about a root.
#[derive(Debug, Clone)]
pub(super) enum LockDecision {
    /// Read this file; importer keys are relative to `dir`.
    Found {
        path: PathBuf,
        kind: LockfileType,
        dir: PathBuf,
    },
    /// The root's lock situation cannot be resolved safely.
    Unknown(String),
    /// The root's configuration establishes that no lock file records the
    /// project: locking is switched off, or the per-project lock file pnpm
    /// was told to keep is missing. The root still governs.
    Unlocked,
    /// No lock file, and no configuration that says where one belongs. A
    /// claiming root like this does not hide a workspace above it.
    NoEvidence,
}

/// The lock decision of workspace root `root` for the manifest in `project`
/// (which may be `root` itself).
pub(super) fn decide(
    root: &DirFacts,
    project: &DirFacts,
    diagnostics: &mut Vec<String>,
) -> LockDecision {
    let lock = match root.root_lock() {
        Ok(lock) => lock,
        Err(reason) => return LockDecision::Unknown(reason),
    };
    let managers = root.managers();
    if let Some(conflict) = &managers.conflict {
        return LockDecision::Unknown(conflict.clone());
    }
    let family = managers.lock_kind();

    if family == Some(LockfileType::Pnpm) {
        let npmrc = match root.npmrc() {
            Ok(config) => config,
            Err(error) => return LockDecision::Unknown(error.clone()),
        };
        let pnpm = root.pnpm();
        if let Some(error) = &pnpm.error {
            return LockDecision::Unknown(error.clone());
        }
        // pnpm 10 computes useLockfile from npmrc before applying the
        // workspace settings. A later YAML "lockfile" does not recompute it.
        // Without a pinned major keep honoring the workspace lockfile flag.
        let pnpm10 = root
            .package_json()
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .and_then(|manifest| manifest.get("packageManager")?.as_str())
            .is_some_and(|spec| spec.starts_with("pnpm@10."));
        let workspace_lock = if pnpm10 {
            pnpm.flag("useLockfile")
        } else {
            pnpm.flag("lockfile")
        };
        let locking = match workspace_lock {
            Some(enabled) => enabled,
            None => match npmrc.flag("lockfile") {
                Ok(Some(enabled)) => enabled,
                Ok(None) => match npmrc.flag("package-lock") {
                    Ok(enabled) => enabled.unwrap_or(true),
                    Err(reason) => return LockDecision::Unknown(reason),
                },
                Err(reason) => return LockDecision::Unknown(reason),
            },
        };
        if !locking {
            if lock.is_some() {
                diagnostics.push(format!(
                    "pnpm locking is disabled, so {} is ignored",
                    root.dir().join("pnpm-lock.yaml").display()
                ));
            }
            return LockDecision::Unlocked;
        }
        // Workspace settings replace the corresponding npmrc settings.
        // A custom directory is unsupported even when both sources name one.
        let custom_dir = match pnpm.get("lockfileDir") {
            Some(dir) => !dir.is_null() && dir.as_str() != Some(""),
            None => npmrc.get("lockfile-dir").is_some(),
        };
        if custom_dir {
            return LockDecision::Unknown(
                "a custom pnpm lockfileDir is set, which ncu does not support".to_string(),
            );
        }
        let per_project = match pnpm.flag("sharedWorkspaceLockfile") {
            Some(shared) => !shared,
            None => match npmrc.flag("shared-workspace-lockfile") {
                Ok(flag) => flag == Some(false),
                Err(reason) => return LockDecision::Unknown(reason),
            },
        };
        if per_project && project.dir() != root.dir() {
            return match project.has_lock(LockfileType::Pnpm) {
                Ok(Some(own)) => LockDecision::Found {
                    path: own,
                    kind: LockfileType::Pnpm,
                    dir: project.dir().to_path_buf(),
                },
                Ok(None) => LockDecision::Unlocked,
                Err(reason) => LockDecision::Unknown(reason),
            };
        }
    }

    if family == Some(LockfileType::Npm) {
        // Checked before the lock file's presence: `package-lock=false` at a
        // root makes it the install context whether or not a lock is on disk.
        let disabled = match root.npmrc() {
            Ok(npmrc) => match npmrc.flag("package-lock") {
                Ok(flag) => flag == Some(false),
                Err(reason) => return LockDecision::Unknown(reason),
            },
            Err(error) => return LockDecision::Unknown(error.clone()),
        };
        if disabled {
            if let Some((path, _)) = &lock {
                diagnostics.push(format!(
                    "npm is configured with package-lock=false, so {} is ignored",
                    path.display()
                ));
            }
            return LockDecision::Unlocked;
        }
    }

    match lock {
        Some((path, kind)) => LockDecision::Found {
            path,
            kind,
            dir: root.dir().to_path_buf(),
        },
        None => LockDecision::NoEvidence,
    }
}

/// An override mechanism declared at the governing root, which means a project
/// without a lock file may still have installed something other than its
/// declared floor.
pub(super) fn resolution_altered(
    root: &DirFacts,
    manifest: Option<&serde_json::Value>,
) -> Option<String> {
    if let Some(parsed) = manifest {
        for field in ["overrides", "resolutions"] {
            if parsed.get(field).is_some() {
                return Some(format!("the root package.json declares `{field}`"));
            }
        }
        if parsed
            .get("pnpm")
            .and_then(|p| p.get("overrides"))
            .is_some()
        {
            return Some("the root package.json declares `pnpm.overrides`".to_string());
        }
    }
    let pnpm = root.pnpm();
    if pnpm.get("overrides").is_some() {
        return Some("pnpm-workspace.yaml declares `overrides`".to_string());
    }
    if let Some(error) = &pnpm.error {
        return Some(error.clone());
    }
    root.pnpmfile().map(str::to_string)
}

pub(super) fn lock_context(root: &DirFacts, manifest: Option<&serde_json::Value>) -> LockContext {
    let yarn_resolutions = manifest.is_some_and(|p| p.get("resolutions").is_some());
    let (yarn_default_protocol, yarn_config_error) = match root.yarnrc_yml_for_lock() {
        Ok(value) => (
            value
                .and_then(|value| value.get("defaultProtocol"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .filter(|p| p != "npm:"),
            None,
        ),
        Err(error) => (None, Some(error)),
    };
    LockContext {
        yarn_resolutions,
        yarn_default_protocol,
        yarn_config_error,
    }
}

/// The importer key of the project in `manifest_dir` inside a path-keyed lock
/// file in `lock_dir`: the relative path, forward slashes, `"."` for the lock
/// file's own project. `None` when `manifest_dir` is not lexically below
/// `lock_dir` (`..` included).
///
/// The key is the lexical spelling, symlinks and all, never the resolved
/// target: npm (`@npmcli/map-workspaces`), pnpm (`getLockfileImporterId` of
/// the discovered directory) and Yarn Berry (`relativeCwd` of the globbed
/// path) all record a workspace under the path their glob produced. A member
/// reached through a symlink is recorded as `link/core`, so that is the key.
/// When one manifest is discovered under several spellings, the detector
/// marks its lock state unknown instead of choosing one here.
pub fn importer_key(lock_dir: &Path, manifest_dir: &Path) -> Option<String> {
    let lock_dir = std::path::absolute(lock_dir).ok()?;
    let manifest_dir = std::path::absolute(manifest_dir).ok()?;
    let relative = manifest_dir.strip_prefix(&lock_dir).ok()?;
    if relative
        .components()
        .any(|c| !matches!(c, Component::Normal(_)))
    {
        return None;
    }
    let key = slash_path(relative);
    Some(if key.is_empty() { ".".to_string() } else { key })
}
