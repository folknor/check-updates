//! Which lock file answers for a manifest, how to address the manifest inside
//! it, and what can redirect resolution when there is none.

use std::path::{Component, Path};

use crate::parsers::{LockContext, LockfileType};

use super::LockfileState;
use super::files::{DirFacts, Npmrc};
use super::membership::{slash_path, uses_pnpm};

/// The lock file governing the manifest in `project`, under the workspace
/// root `root`.
pub(super) fn select_lockfile(
    root: &DirFacts,
    project: &DirFacts,
    diagnostics: &mut Vec<String>,
    unlocked: impl Fn() -> LockfileState,
) -> LockfileState {
    let lock = match root.root_lock() {
        Ok(lock) => lock,
        Err(reason) => return LockfileState::Unknown(reason),
    };
    let kind = lock.as_ref().map(|(_, kind)| *kind);
    let pnpm_context = uses_pnpm(root, kind);
    let empty = Npmrc {
        entries: Vec::new(),
    };
    let npmrc = if pnpm_context || matches!(kind, None | Some(LockfileType::Npm)) {
        match root.npmrc() {
            Ok(config) => config,
            Err(error) => return LockfileState::Unknown(error.clone()),
        }
    } else {
        &empty
    };

    if pnpm_context {
        let pnpm = root.pnpm();
        if let Some(error) = &pnpm.error {
            return LockfileState::Unknown(error.clone());
        }
        if pnpm.get("lockfileDir").is_some() || npmrc.get("lockfile-dir").is_some() {
            return LockfileState::Unknown(
                "a custom pnpm lockfileDir is set, which ncu does not support".to_string(),
            );
        }
        if pnpm.flag("lockfile") == Some(false) || npmrc.is_false("lockfile") {
            if lock.is_some() {
                diagnostics.push(format!(
                    "pnpm is configured with lockfile: false, so {} is ignored",
                    root.dir().join("pnpm-lock.yaml").display()
                ));
            }
            return unlocked();
        }
        // Per-project lock files only when pnpm is explicitly told so.
        if project.dir() != root.dir()
            && (pnpm.flag("sharedWorkspaceLockfile") == Some(false)
                || npmrc.is_false("shared-workspace-lockfile"))
        {
            return match project.has_lock(LockfileType::Pnpm) {
                Some(own) => LockfileState::Found {
                    path: own,
                    kind: LockfileType::Pnpm,
                    dir: project.dir().to_path_buf(),
                },
                None => unlocked(),
            };
        }
    }

    let Some((path, kind)) = lock else {
        return unlocked();
    };
    if kind == LockfileType::Npm && npmrc.is_false("package-lock") {
        diagnostics.push(format!(
            "npm is configured with package-lock=false, so {} is ignored",
            path.display()
        ));
        return unlocked();
    }
    LockfileState::Found {
        path,
        kind,
        dir: root.dir().to_path_buf(),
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

/// The importer key of the project in `manifest_dir` inside a lock file in
/// `lock_dir`: the relative path, forward slashes, `"."` for the lock file's
/// own project. `None` when `manifest_dir` is not lexically below `lock_dir`,
/// or when the lexical path and the filesystem disagree about which directory
/// it names (a symlink in between) - then the key would name another importer.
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
    let same_dir = std::fs::canonicalize(lock_dir.join(relative)).ok()?
        == std::fs::canonicalize(&manifest_dir).ok()?;
    if !same_dir {
        return None;
    }
    let key = slash_path(relative);
    Some(if key.is_empty() { ".".to_string() } else { key })
}
