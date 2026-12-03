//! Which manifests to check, and which lock file answers for them.
//!
//! Three questions that must stay separate, because each has its own failure
//! mode when it is answered from the other two:
//!
//! - **Membership**: which directories are workspace members. That is the
//!   package manager's rule, not a union of every file that could declare
//!   members: pnpm reads `pnpm-workspace.yaml` and ignores `package.json`
//!   `workspaces`; npm, yarn and bun read `package.json` `workspaces`. The
//!   manager is identified by the lock file sitting next to the declaration.
//! - **Ownership**: which lock file governs a project. A project claimed by an
//!   ancestor workspace is governed by that workspace's lock file, never by a
//!   stray lock file of its own (npm and yarn ignore those), except where pnpm
//!   is explicitly told to keep per-project lock files.
//! - **Eligibility**: whether the governing lock file may be read at all
//!   (`lockfile: false` makes pnpm ignore one that is still on disk).
//!
//! A missing importer inside the governing lock file is answered by the lock
//! file lookup as "no importer", not by switching to some other lock file.

use anyhow::Result;
use check_updates_core::installed::UnknownReason;
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use crate::parsers::{LockContext, LockfileType};

/// Directory names that never contain a workspace member's own `package.json`,
/// only installed or vendored third-party copies of one.
const NEVER_A_MEMBER: &[&str] = &["node_modules", "bower_components", "jspm_packages"];

/// Detected package.json file
#[derive(Debug, Clone)]
pub struct DetectedFile {
    pub path: PathBuf,
}

/// Workspace member patterns, as the governing package manager reads them.
#[derive(Debug, Clone, Default)]
struct Membership {
    include: Vec<String>,
    /// Active workspace exclusions after reading the manager's pattern list.
    exclude: Vec<String>,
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
    /// An ancestor's workspace configuration could not be read, so whether it
    /// claims the project - and so which lock file governs it - is unknown.
    Unknowable(String),
}

/// The nearest claiming ancestor that holds a lock file governs `project`;
/// failing that, the nearest claiming ancestor at all. A rejection does not
/// end the search, and neither does a lock-less nested workspace: an
/// intermediate declaration must not hide the workspace above it that
/// actually installed this project.
fn governor(project: &Path, diagnostics: &mut Vec<String>) -> Governor {
    let mut nearest_claim = None;
    for ancestor in project.ancestors().skip(1) {
        let lock = root_lock(ancestor);
        match membership_at(ancestor, &lock, diagnostics) {
            Err(reason) => return Governor::Unknowable(reason),
            Ok(Some(membership)) if claims(&membership, ancestor, project) => {
                if matches!(lock, Ok(Some(_))) {
                    return Governor::Ancestor(ancestor.to_path_buf());
                }
                if nearest_claim.is_none() {
                    nearest_claim = Some(ancestor.to_path_buf());
                }
            }
            Ok(_) => {}
        }
    }
    nearest_claim.map_or(Governor::Itself, Governor::Ancestor)
}

/// The full context for the manifest in `dir`, given who governs it.
fn manifest_context(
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
                registries: RegistryConfig {
                    uncertain: true,
                    ..RegistryConfig::default()
                },
            };
        }
    };
    let pnpm = PnpmConfig::read(&root);
    let manifest_path = root.join("package.json");
    let root_manifest = read_optional_config(&manifest_path).and_then(|content| {
        content
            .map(|content| {
                serde_json::from_str::<serde_json::Value>(&content).map_err(|error| {
                    format!("{} could not be read: {error}", manifest_path.display())
                })
            })
            .transpose()
    });
    let manifest = root_manifest.as_ref().ok().and_then(Option::as_ref);
    let lock_context = lock_context(&root, manifest);
    // Yarn applies the default protocol to bare semver ranges before resolution.
    let yarn_redirect = lock_context
        .yarn_default_protocol
        .as_deref()
        .filter(|_| matches!(declared_manager(manifest), None | Some("yarn")));
    let unlocked = || {
        // pnpm runs a member's own hooks before the root's, so both count.
        let reason = root_manifest
            .as_ref()
            .err()
            .cloned()
            .or_else(|| resolution_altered(&root, &pnpm, manifest))
            .or_else(|| pnpmfile_at(dir))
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
    let lockfile = select_lockfile(&root, dir, &pnpm, diagnostics, unlocked);
    let lockfile = match (lockfile, &root_manifest) {
        (
            LockfileState::Found {
                kind: LockfileType::Yarn,
                ..
            },
            Err(error),
        ) => LockfileState::Unknown(error.clone()),
        (state, _) => state,
    };
    let mut registries = RegistryConfig::read(&root, manifest, &lockfile, &pnpm);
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
    pub fn workspace(&self) -> Result<Workspace> {
        let mut diagnostics = Vec::new();
        let project = std::path::absolute(&self.project_path)?;

        let project_governor = governor(&project, &mut diagnostics);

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
            Governor::Itself => {
                let lock = root_lock(&project);
                let membership = match membership_at(&project, &lock, &mut diagnostics) {
                    Ok(membership) => membership,
                    Err(reason) => {
                        diagnostics
                            .push(format!("{reason}; its workspace members were not checked"));
                        None
                    }
                };
                self.manifests(membership.as_ref(), &mut diagnostics)?
            }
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
                manifest_context(file, &dir, &project_governor, &mut diagnostics)
            } else {
                let member_governor = governor(&dir, &mut diagnostics);
                manifest_context(file, &dir, &member_governor, &mut diagnostics)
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

    fn manifests(
        &self,
        membership: Option<&Membership>,
        diagnostics: &mut Vec<String>,
    ) -> Result<Vec<DetectedFile>> {
        let mut detected = Vec::new();

        let package_json = self.project_path.join("package.json");
        if !package_json.exists() {
            return Ok(detected);
        }

        // Overlapping workspace patterns can discover the same manifest
        // under several paths. Read each canonical file once.
        let mut seen = HashSet::new();
        seen.insert(normalize(&package_json));
        detected.push(DetectedFile {
            path: package_json.clone(),
        });

        let Some(membership) = membership else {
            return Ok(detected);
        };
        for pattern in &membership.include {
            for path in self.expand_workspace_pattern(pattern, diagnostics) {
                if self.is_negated(&path, membership) {
                    continue;
                }
                if seen.insert(normalize(&path)) {
                    detected.push(DetectedFile { path });
                }
            }
        }

        Ok(detected)
    }

    fn is_negated(&self, manifest: &Path, membership: &Membership) -> bool {
        let Some(dir) = manifest.parent() else {
            return false;
        };
        let Ok(relative) = dir.strip_prefix(&self.project_path) else {
            return false;
        };
        let relative = slash_path(relative);
        membership
            .exclude
            .iter()
            .any(|pattern| pattern_matches(pattern, &relative))
    }

    /// True when `path` lies inside a directory that cannot hold a workspace member:
    /// an installed-package tree (`node_modules/` and friends) or a hidden directory.
    ///
    /// Only the components below `project_path` are examined, so running ncu on a
    /// project that itself happens to live under some `node_modules/` still works.
    fn is_excluded(&self, path: &Path) -> bool {
        let Ok(relative) = path.strip_prefix(&self.project_path) else {
            return false;
        };
        is_excluded_relative(relative)
    }

    /// Expand a workspace pattern (may contain globs).
    ///
    /// `"workspaces": ["packages/**"]` is legal and common, and `**` descends into
    /// `packages/*/node_modules/`, where every installed transitive package carries a
    /// `package.json`. Without a guard ncu parses and registry-queries thousands of
    /// third-party manifests, and `-u` rewrites files inside `node_modules`. So every
    /// glob hit is filtered through `is_excluded` before it is accepted.
    ///
    /// A workspace pattern is a glob, not a walk, so the exclusion is spelled out by
    /// hand. The one thing that costs us is gitignore awareness: a gitignored directory
    /// that is not one of `NEVER_A_MEMBER` and is not hidden is still matched. Closing
    /// that gap needs a dependency such as `ignore = "0.4"` in `ncu/Cargo.toml`, after
    /// which this could become an `ignore::WalkBuilder` walk whose results are matched
    /// against `glob::Pattern`.
    ///
    /// Only the workspace pattern itself is glob syntax. The project path was chosen by
    /// the user's filesystem, not written into `package.json`, so a directory literally
    /// named `a[b]` or `v*` must not be reinterpreted as a pattern; the prefix is
    /// escaped before the member pattern is spliced onto it. Same rule as ccu's
    /// `expand_workspace_member`.
    ///
    /// A pattern that will not compile, or a directory the walk cannot read,
    /// is a diagnostic: either can drop whole members from the report.
    fn expand_workspace_pattern(
        &self,
        pattern: &str,
        diagnostics: &mut Vec<String>,
    ) -> Vec<PathBuf> {
        let mut results = Vec::new();
        let pattern_str = format!(
            "{}/{}",
            Self::escape_glob_prefix(&self.project_path),
            PathBuf::from(normalize_pattern(pattern))
                .join("package.json")
                .to_string_lossy()
        );

        match glob::glob(&pattern_str) {
            Ok(paths) => {
                for entry in paths {
                    match entry {
                        Ok(entry) if entry.is_file() && !self.is_excluded(&entry) => {
                            results.push(entry);
                        }
                        Ok(_) => {}
                        Err(e) => diagnostics.push(format!(
                            "workspace pattern {pattern:?}: could not read {}: {}",
                            e.path().display(),
                            e.error()
                        )),
                    }
                }
            }
            Err(e) => diagnostics.push(format!(
                "workspace pattern {pattern:?} is not a valid glob ({e}); its members were not checked"
            )),
        }

        results.sort();
        results
    }

    /// Escape glob metacharacters in a path that is data, not pattern.
    ///
    /// `glob::Pattern::escape` wraps `*`, `?` and `[` in character classes.
    fn escape_glob_prefix(path: &Path) -> String {
        glob::Pattern::escape(&path.to_string_lossy())
    }
}

/// The lock files present in `dir`. `bun.lock` and `bun.lockb` are one format;
/// the text file is preferred.
fn lockfiles_at(dir: &Path) -> Vec<(PathBuf, LockfileType)> {
    let mut found: Vec<(PathBuf, LockfileType)> = Vec::new();
    for (name, kind) in LockfileType::FILES {
        let path = dir.join(name);
        if path.is_file() && !found.iter().any(|(_, k)| *k == kind) {
            found.push((path, kind));
        }
    }
    found
}

/// The lock candidates identify one manager, or leave ownership ambiguous.
fn root_lock(dir: &Path) -> Result<Option<(PathBuf, LockfileType)>, String> {
    let locks = lockfiles_at(dir);
    if locks.len() <= 1 {
        return Ok(locks.into_iter().next());
    }
    let names: Vec<_> = locks
        .iter()
        .filter_map(|(path, _)| path.file_name().map(|name| name.to_string_lossy()))
        .collect();
    Err(format!(
        "{} holds lock files of several package managers ({})",
        dir.display(),
        names.join(", ")
    ))
}

fn uses_pnpm(dir: &Path, lock: Option<LockfileType>) -> bool {
    match lock {
        Some(kind) => kind == LockfileType::Pnpm,
        None => dir.join("pnpm-workspace.yaml").is_file(),
    }
}

/// The workspace membership declared at `dir`, read by the rule of the
/// package manager whose lock file sits there. `Ok(None)` when `dir` declares
/// no workspace. `Err` when an unreadable membership file or competing
/// managers leave workspace membership unclear.
fn membership_at(
    dir: &Path,
    lock: &Result<Option<(PathBuf, LockfileType)>, String>,
    diagnostics: &mut Vec<String>,
) -> Result<Option<Membership>, String> {
    let lock = match lock {
        Ok(lock) => lock,
        Err(message) => {
            // A manifest that exists but cannot be read may declare a workspace.
            let manifest = dir.join("package.json");
            let declares = dir.join("pnpm-workspace.yaml").is_file()
                || (manifest.exists()
                    && std::fs::read_to_string(&manifest)
                        .ok()
                        .and_then(|c| serde_json::from_str::<serde_json::Value>(&c).ok())
                        .is_none_or(|p| p.get("workspaces").is_some()));
            if declares {
                return Err(message.clone());
            }
            diagnostics.push(message.clone());
            return Ok(None);
        }
    };

    if uses_pnpm(dir, lock.as_ref().map(|(_, kind)| *kind)) {
        let config = PnpmConfig::read(dir);
        if let Some(error) = &config.error {
            return Err(error.clone());
        }
        let Some(patterns) = config
            .value
            .as_ref()
            .and_then(|v| v.get("packages"))
            .and_then(|v| v.as_sequence())
        else {
            return Ok(None);
        };
        let mut membership = Membership::default();
        for pattern in patterns.iter().filter_map(|p| p.as_str()) {
            match pattern.strip_prefix('!') {
                Some(negated) => membership.exclude.extend(expanded_patterns(negated)),
                None => membership.include.extend(expanded_patterns(pattern)),
            }
        }
        return Ok(Some(membership));
    }

    let manifest = dir.join("package.json");
    if !manifest.exists() {
        return Ok(None);
    }
    let parsed: serde_json::Value = std::fs::read_to_string(&manifest)
        .map_err(|e| e.to_string())
        .and_then(|c| serde_json::from_str(&c).map_err(|e| e.to_string()))
        .map_err(|e| format!("{} could not be read: {e}", manifest.display()))?;
    let Some(workspaces) = parsed.get("workspaces") else {
        return Ok(None);
    };
    // npm/yarn: an array, or yarn's { "packages": [...] }.
    let Some(list) = workspaces
        .as_array()
        .or_else(|| workspaces.get("packages").and_then(|v| v.as_array()))
    else {
        return Ok(None);
    };
    let patterns = list.iter().filter_map(serde_json::Value::as_str);
    let membership = if lock
        .as_ref()
        .is_none_or(|(_, kind)| *kind == LockfileType::Npm)
    {
        npm_membership(patterns)
    } else {
        Membership {
            include: patterns.map(normalize_pattern).collect(),
            exclude: Vec::new(),
        }
    };
    Ok(Some(membership))
}

fn npm_membership<'a>(patterns: impl Iterator<Item = &'a str>) -> Membership {
    let mut membership = Membership::default();
    for raw in patterns {
        let pattern = raw.trim_start_matches('!');
        let negated = (raw.len() - pattern.len()) % 2 == 1;
        let pattern = pattern.strip_prefix("./").unwrap_or(pattern);
        let pattern = normalize_pattern(pattern.trim_start_matches('/'));
        if negated {
            membership.exclude.push(pattern);
        } else {
            // npm's map-workspaces matches the later positive pattern text
            // against earlier exclusions, removing any that it matches.
            membership.exclude.retain(|excluded| {
                !expanded_patterns(excluded).any(|glob| pattern_matches(&glob, &pattern))
            });
            membership.include.push(pattern);
        }
    }
    let exclude: Vec<_> = membership
        .exclude
        .iter()
        .flat_map(|p| expanded_patterns(p))
        .collect();
    let include = membership
        .include
        .into_iter()
        .filter(|p| !exclude.iter().any(|glob| pattern_matches(glob, p)))
        .flat_map(|p| expanded_patterns(&p))
        .collect();
    Membership { include, exclude }
}

/// Expand only the manifest pattern, before a project path is attached.
fn expanded_patterns(pattern: &str) -> impl Iterator<Item = String> + use<> {
    brace_expansion::expand(pattern)
        .into_iter()
        .map(|pattern| normalize_pattern(&pattern))
}

/// Whether `membership`, declared at `root`, makes `project` a member.
fn claims(membership: &Membership, root: &Path, project: &Path) -> bool {
    let Ok(relative) = project.strip_prefix(root) else {
        return false;
    };
    if relative.as_os_str().is_empty() || is_excluded_relative(relative) {
        return false;
    }
    let relative = slash_path(relative);
    membership
        .include
        .iter()
        .any(|p| pattern_matches(p, &relative))
        && !membership
            .exclude
            .iter()
            .any(|p| pattern_matches(p, &relative))
}

fn pattern_matches(pattern: &str, relative: &str) -> bool {
    let options = glob::MatchOptions {
        require_literal_separator: true,
        ..glob::MatchOptions::new()
    };
    let trailing_globstar = pattern == "**" || pattern.ends_with("/**");
    glob::Pattern::new(pattern).is_ok_and(|p| {
        // glob's recursive wildcard consumes complete path components,
        // including their separators. Here the subject names a directory.
        p.matches_with(relative, options)
            || (trailing_globstar && p.matches_with(&format!("{relative}/"), options))
    })
}

/// `./packages/*/` and `packages/*` are the same pattern.
fn normalize_pattern(pattern: &str) -> String {
    let trimmed = pattern.trim();
    let trimmed = trimmed.strip_prefix("./").unwrap_or(trimmed);
    trimmed.trim_end_matches('/').to_string()
}

fn is_excluded_relative(relative: &Path) -> bool {
    relative.components().any(|component| {
        let Component::Normal(name) = component else {
            return false;
        };
        let Some(name) = name.to_str() else {
            return false;
        };
        if name == "package.json" {
            return false;
        }
        NEVER_A_MEMBER.contains(&name) || name.starts_with('.')
    })
}

/// A relative path in the forward-slash form lock files and patterns use.
fn slash_path(relative: &Path) -> String {
    relative
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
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

/// `pnpm-workspace.yaml`, parsed once.
///
/// A file that exists but cannot be read or parsed is recorded as `error`,
/// not treated as absent: it may hold the membership, overrides or lock-file
/// settings that decide how installed versions are read, and pnpm refusing to
/// run on it now says nothing about what it installed before.
struct PnpmConfig {
    value: Option<serde_yaml::Value>,
    error: Option<String>,
}

impl PnpmConfig {
    fn read(dir: &Path) -> Self {
        let path = dir.join("pnpm-workspace.yaml");
        if !path.exists() {
            return Self {
                value: None,
                error: None,
            };
        }
        let parsed = std::fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|c| serde_yaml::from_str::<serde_yaml::Value>(&c).map_err(|e| e.to_string()));
        match parsed {
            Ok(value) => Self {
                value: Some(value),
                error: None,
            },
            Err(e) => Self {
                value: None,
                error: Some(format!("{} could not be read: {e}", path.display())),
            },
        }
    }

    fn get(&self, key: &str) -> Option<&serde_yaml::Value> {
        self.value.as_ref()?.get(key)
    }

    fn flag(&self, key: &str) -> Option<bool> {
        self.get(key)?.as_bool()
    }
}

/// The root `.npmrc`, as `key=value` lines. Only consulted for the handful of
/// settings that decide whether and where a lock file is read.
struct Npmrc {
    entries: Vec<(String, String)>,
}

impl Npmrc {
    fn read(dir: &Path) -> Result<Self, String> {
        let entries = read_optional_config(&dir.join(".npmrc"))?
            .map(|content| {
                content
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.starts_with('#') && !l.starts_with(';'))
                    .filter_map(|l| l.split_once('='))
                    .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
                    .collect()
            })
            .unwrap_or_default();
        Ok(Self { entries })
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.entries
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    fn is_false(&self, key: &str) -> bool {
        self.get(key) == Some("false")
    }
}

/// Registry selectors from the governing project's package manager config.
#[derive(Debug, Clone, Default)]
pub struct RegistryConfig {
    default: Option<bool>,
    scopes: std::collections::HashMap<String, bool>,
    uncertain: bool,
    yarn_redirects_bare_ranges: bool,
}

fn declared_manager(manifest: Option<&serde_json::Value>) -> Option<&str> {
    manifest
        .and_then(|manifest| manifest.get("packageManager")?.as_str())
        .and_then(|manager| manager.split_once('@').map(|(name, _)| name))
}

impl RegistryConfig {
    pub(crate) fn for_manifest(path: &Path) -> Self {
        let root = path.parent().unwrap_or_else(|| Path::new("."));
        Self::read(
            root,
            None,
            &LockfileState::Unlocked(Ok(())),
            &PnpmConfig::read(root),
        )
    }

    fn read(
        root: &Path,
        manifest: Option<&serde_json::Value>,
        lockfile: &LockfileState,
        pnpm: &PnpmConfig,
    ) -> Self {
        let manager = declared_manager(manifest).or(match lockfile {
            LockfileState::Found { kind, .. } => Some(match kind {
                LockfileType::Npm => "npm",
                LockfileType::Pnpm => "pnpm",
                LockfileType::Yarn => "yarn",
                LockfileType::Bun => "bun",
            }),
            _ => None,
        });
        let mut config = Self::default();
        if let Err(()) = config.read_selectors(root, manager, pnpm) {
            config.uncertain = true;
        }
        config
    }

    fn read_selectors(
        &mut self,
        root: &Path,
        manager: Option<&str>,
        pnpm: &PnpmConfig,
    ) -> Result<(), ()> {
        // These are project selectors. User/global config and installer flags
        // can differ from the historical invocation and are not reconstructed.
        let npmrc = Npmrc::read(root).map_err(|_| ())?;
        for (key, value) in npmrc.entries {
            let value = value
                .split(['#', ';'])
                .next()
                .unwrap_or_default()
                .trim()
                .trim_matches(['"', '\'']);
            if key == "registry" {
                self.default = Some(is_public_registry(value));
            } else if let Some(scope) = key
                .strip_prefix('@')
                .and_then(|key| key.strip_suffix(":registry"))
            {
                self.scopes
                    .insert(scope.to_string(), is_public_registry(value));
            }
        }
        let npmrc_default = self.default;
        let npmrc_scopes = self.scopes.clone();
        if matches!(manager, None | Some("pnpm")) {
            if pnpm.error.is_some() {
                return Err(());
            }
            if let Some(registry) = pnpm.get("registry") {
                self.default = Some(registry.as_str().is_some_and(is_public_registry));
            }
            if let Some(registries) = pnpm.get("registries") {
                for (scope, registry) in registries.as_mapping().ok_or(())? {
                    let scope = scope.as_str().ok_or(())?;
                    let Some(scope) = scope.strip_prefix('@') else {
                        // The structured URL-to-pattern form cannot be
                        // reduced to the scope selectors used here.
                        return Err(());
                    };
                    self.scopes.insert(
                        scope.to_string(),
                        registry.as_str().is_some_and(is_public_registry),
                    );
                }
            }
        }
        if matches!(manager, None | Some("yarn"))
            && let Some(content) = read_optional_config(&root.join(".yarnrc")).map_err(|_| ())?
        {
            for (key, value) in content
                .lines()
                .filter_map(|line| line.trim().split_once(char::is_whitespace))
            {
                if matches!(key, "registry" | "--registry" | "--install.registry") {
                    self.default = Some(is_public_registry(value.trim().trim_matches(['"', '\''])));
                }
            }
        }
        if matches!(manager, None | Some("yarn"))
            && let Some(content) =
                read_optional_config(&root.join(".yarnrc.yml")).map_err(|_| ())?
        {
            let config: serde_yaml::Value = serde_yaml::from_str(&content).map_err(|_| ())?;
            if let Some(value) = config.get("npmRegistryServer") {
                self.default = Some(value.as_str().is_some_and(is_public_registry));
            }
            if let Some(scopes) = config.get("npmScopes") {
                for (scope, settings) in scopes.as_mapping().ok_or(())? {
                    if let Some(value) = settings.get("npmRegistryServer") {
                        self.scopes.insert(
                            scope.as_str().ok_or(())?.to_string(),
                            value.as_str().is_some_and(is_public_registry),
                        );
                    }
                }
            }
        }
        if matches!(manager, None | Some("bun"))
            && let Some(content) =
                read_optional_config(&root.join("bunfig.toml")).map_err(|_| ())?
        {
            let config: toml::Table = toml::from_str(&content).map_err(|_| ())?;
            if let Some(install) = config.get("install") {
                if let Some(registry) = install.get("registry") {
                    self.default = Some(bun_registry_is_public(registry));
                }
                if let Some(scopes) = install.get("scopes") {
                    for (scope, registry) in scopes.as_table().ok_or(())? {
                        self.scopes.insert(
                            scope.trim_start_matches('@').to_string(),
                            bun_registry_is_public(registry),
                        );
                    }
                }
            }
        }
        if manager.is_none() {
            if npmrc_default == Some(false) {
                self.default = Some(false);
            }
            self.scopes
                .extend(npmrc_scopes.into_iter().filter(|(_, public)| !public));
        }
        Ok(())
    }

    pub fn source(&self, name: &str) -> check_updates_core::types::Source {
        self.source_for_declaration(name, false)
    }

    pub(crate) fn source_for_declaration(
        &self,
        name: &str,
        explicit_npm: bool,
    ) -> check_updates_core::types::Source {
        use check_updates_core::types::Source;
        if self.uncertain || (self.yarn_redirects_bare_ranges && !explicit_npm) {
            return Source::AmbiguousRegistry;
        }
        let scoped = name
            .strip_prefix('@')
            .and_then(|name| name.split_once('/'))
            .and_then(|(scope, _)| self.scopes.get(scope))
            .copied();
        if scoped.or(self.default).unwrap_or(true) {
            Source::Npm
        } else {
            Source::AlternateRegistry
        }
    }
}

fn bun_registry_is_public(registry: &toml::Value) -> bool {
    registry
        .as_str()
        .or_else(|| registry.get("url")?.as_str())
        .is_some_and(is_public_registry)
}

fn is_public_registry(value: &str) -> bool {
    reqwest::Url::parse(value).is_ok_and(|url| {
        crate::npm::is_public_registry_host(&url)
            && url.path() == "/"
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    })
}

fn select_lockfile(
    root: &Path,
    project: &Path,
    pnpm: &PnpmConfig,
    diagnostics: &mut Vec<String>,
    unlocked: impl Fn() -> LockfileState,
) -> LockfileState {
    let lock = match root_lock(root) {
        Ok(lock) => lock,
        Err(reason) => return LockfileState::Unknown(reason),
    };
    let kind = lock.as_ref().map(|(_, kind)| *kind);
    let pnpm_context = uses_pnpm(root, kind);
    let npmrc = if pnpm_context || matches!(kind, None | Some(LockfileType::Npm)) {
        match Npmrc::read(root) {
            Ok(config) => config,
            Err(error) => return LockfileState::Unknown(error),
        }
    } else {
        Npmrc {
            entries: Vec::new(),
        }
    };

    if pnpm_context {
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
                    root.join("pnpm-lock.yaml").display()
                ));
            }
            return unlocked();
        }
        // Per-project lock files only when pnpm is explicitly told so.
        if project != root
            && (pnpm.flag("sharedWorkspaceLockfile") == Some(false)
                || npmrc.is_false("shared-workspace-lockfile"))
        {
            let own = project.join("pnpm-lock.yaml");
            return if own.is_file() {
                LockfileState::Found {
                    path: own,
                    kind: LockfileType::Pnpm,
                    dir: project.to_path_buf(),
                }
            } else {
                unlocked()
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
        dir: root.to_path_buf(),
    }
}

/// An override mechanism declared at the governing root, which means a project
/// without a lock file may still have installed something other than its
/// declared floor.
fn resolution_altered(
    root: &Path,
    pnpm: &PnpmConfig,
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
    if pnpm.get("overrides").is_some() {
        return Some("pnpm-workspace.yaml declares `overrides`".to_string());
    }
    if let Some(error) = &pnpm.error {
        return Some(error.clone());
    }
    pnpmfile_at(root)
}

/// A pnpm hooks file in `dir`, which can rewrite what gets installed.
fn pnpmfile_at(dir: &Path) -> Option<String> {
    [".pnpmfile.cjs", ".pnpmfile.mjs"]
        .into_iter()
        .find(|hook| dir.join(hook).is_file())
        .map(|hook| format!("{} can rewrite resolution", dir.join(hook).display()))
}

fn lock_context(root: &Path, manifest: Option<&serde_json::Value>) -> LockContext {
    let yarn_resolutions = manifest.is_some_and(|p| p.get("resolutions").is_some());
    let yarnrc = root.join(".yarnrc.yml");
    let mut yarn_config_error = None;
    let mut yarn_default_protocol = None;
    if yarnrc.exists() {
        match std::fs::read_to_string(&yarnrc)
            .map_err(|e| e.to_string())
            .and_then(|c| serde_yaml::from_str::<serde_yaml::Value>(&c).map_err(|e| e.to_string()))
        {
            Ok(value) => {
                yarn_default_protocol = value
                    .get("defaultProtocol")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .filter(|p| p != "npm:");
            }
            Err(e) => {
                yarn_config_error = Some(format!("{} could not be read: {e}", yarnrc.display()));
            }
        }
    }
    LockContext {
        yarn_resolutions,
        yarn_default_protocol,
        yarn_config_error,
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn write_package_json(dir: &Path, body: &str) -> Result<()> {
        fs::create_dir_all(dir)?;
        fs::write(dir.join("package.json"), body)?;
        Ok(())
    }

    #[test]
    fn recursive_workspace_glob_skips_node_modules() -> Result<()> {
        let tmp = TempDir::new()?;
        let root = tmp.path();

        write_package_json(root, r#"{"name":"root","workspaces":["packages/**"]}"#)?;
        write_package_json(&root.join("packages/a"), r#"{"name":"a"}"#)?;
        write_package_json(&root.join("packages/b"), r#"{"name":"b"}"#)?;
        // Installed third-party copies that "packages/**" also matches.
        write_package_json(
            &root.join("packages/a/node_modules/lodash"),
            r#"{"name":"lodash"}"#,
        )?;
        write_package_json(
            &root.join("packages/a/node_modules/@scope/pkg"),
            r#"{"name":"@scope/pkg"}"#,
        )?;
        write_package_json(
            &root.join("packages/b/node_modules/left-pad"),
            r#"{"name":"left-pad"}"#,
        )?;

        let detected = ProjectDetector::new(root.to_path_buf())
            .workspace()?
            .manifests;
        let paths: Vec<_> = detected.iter().map(|d| d.file.path.clone()).collect();

        assert_eq!(paths.len(), 3, "detected: {paths:?}");
        assert!(
            paths
                .iter()
                .all(|p| !p.components().any(|c| c.as_os_str() == "node_modules")),
            "detected: {paths:?}"
        );
        Ok(())
    }

    #[test]
    fn recursive_workspace_glob_skips_hidden_directories() -> Result<()> {
        let tmp = TempDir::new()?;
        let root = tmp.path();

        write_package_json(root, r#"{"name":"root","workspaces":["packages/**"]}"#)?;
        write_package_json(&root.join("packages/a"), r#"{"name":"a"}"#)?;
        write_package_json(&root.join("packages/.cache/stale"), r#"{"name":"stale"}"#)?;

        let detected = ProjectDetector::new(root.to_path_buf())
            .workspace()?
            .manifests;
        assert_eq!(detected.len(), 2, "detected: {detected:?}");
        Ok(())
    }

    #[test]
    fn overlapping_patterns_yield_each_manifest_once() -> Result<()> {
        let tmp = TempDir::new()?;
        let root = tmp.path();

        write_package_json(
            root,
            r#"{"name":"root","workspaces":["packages/*","packages/**","."]}"#,
        )?;
        write_package_json(&root.join("packages/a"), r#"{"name":"a"}"#)?;
        write_package_json(&root.join("packages/b"), r#"{"name":"b"}"#)?;

        let detected = ProjectDetector::new(root.to_path_buf())
            .workspace()?
            .manifests;
        let mut normalized: Vec<_> = detected.iter().map(|d| normalize(&d.file.path)).collect();
        let total = normalized.len();
        normalized.sort();
        normalized.dedup();

        assert_eq!(total, 3, "detected: {detected:?}");
        assert_eq!(normalized.len(), total, "duplicate manifests: {detected:?}");
        Ok(())
    }

    #[test]
    fn npm_braces_and_negation_control_discovery_and_lock_ownership() -> Result<()> {
        let tmp = TempDir::new()?;
        let root = tmp.path();
        write_package_json(
            root,
            r#"{"name":"root","workspaces":["packages/{a,b,c}","!packages/{b,d}","!!extras/{keep,also}"]}"#,
        )?;
        let lockfile = root.join("package-lock.json");
        fs::write(&lockfile, "{}")?;
        for path in ["packages/a", "packages/b", "packages/c", "extras/keep"] {
            write_package_json(&root.join(path), "{}")?;
        }

        let workspace = ProjectDetector::new(root.to_path_buf()).workspace()?;
        let paths: Vec<_> = workspace
            .manifests
            .iter()
            .map(|manifest| manifest.file.path.clone())
            .collect();
        assert_eq!(
            paths,
            [
                root.join("package.json"),
                root.join("packages/a/package.json"),
                root.join("packages/c/package.json"),
                root.join("extras/keep/package.json"),
            ]
        );

        let included = ProjectDetector::new(root.join("packages/c")).workspace()?;
        assert!(matches!(
            &included.manifests[0].lockfile,
            LockfileState::Found { path, .. } if path == &lockfile
        ));
        let excluded = ProjectDetector::new(root.join("packages/b")).workspace()?;
        assert!(matches!(
            excluded.manifests[0].lockfile,
            LockfileState::Unlocked(_)
        ));
        Ok(())
    }

    #[test]
    fn later_npm_positive_pattern_cancels_a_matching_exclusion() {
        let membership =
            npm_membership(["packages/**", "!packages/b/**", "packages/b/a"].into_iter());
        let root = Path::new("root");
        assert!(claims(&membership, root, &root.join("packages/b/a")));
        assert!(claims(&membership, root, &root.join("packages/b/other")));

        let membership = npm_membership(["packages/**", "!packages/b/**"].into_iter());
        assert!(!claims(&membership, root, &root.join("packages/b")));
        assert!(!claims(&membership, root, &root.join("packages/b/a")));
        assert!(claims(&membership, root, &root.join("packages/a")));
    }

    #[test]
    fn yarn_object_workspaces_are_expanded() -> Result<()> {
        let tmp = TempDir::new()?;
        let root = tmp.path();

        write_package_json(
            root,
            r#"{"name":"root","workspaces":{"packages":["packages/*"],"nohoist":["**/react"]}}"#,
        )?;
        write_package_json(&root.join("packages/a"), r#"{"name":"a"}"#)?;

        let detected = ProjectDetector::new(root.to_path_buf())
            .workspace()?
            .manifests;
        assert_eq!(detected.len(), 2, "detected: {detected:?}");
        Ok(())
    }

    #[test]
    fn project_inside_node_modules_still_detects_its_own_members() -> Result<()> {
        let tmp = TempDir::new()?;
        let root = tmp.path().join("node_modules/some-pkg");

        write_package_json(&root, r#"{"name":"some-pkg","workspaces":["packages/*"]}"#)?;
        write_package_json(&root.join("packages/a"), r#"{"name":"a"}"#)?;

        let detected = ProjectDetector::new(root.clone()).workspace()?.manifests;
        assert_eq!(detected.len(), 2, "detected: {detected:?}");
        Ok(())
    }

    // The project path is data, not pattern. A directory literally named `app[1]`
    // used to be spliced raw into the glob, where `[1]` became a character class
    // matching the single character `1` - so the directory never matched itself and
    // every workspace member vanished.
    #[test]
    fn metacharacters_in_the_project_path_are_literal() -> Result<()> {
        let tmp = TempDir::new()?;
        let root = tmp.path().join("app[1]");

        write_package_json(&root, r#"{"name":"root","workspaces":["packages/*"]}"#)?;
        write_package_json(&root.join("packages/a"), r#"{"name":"a"}"#)?;

        let detected = ProjectDetector::new(root.clone()).workspace()?.manifests;
        assert_eq!(detected.len(), 2, "detected: {detected:?}");
        Ok(())
    }

    // `*` and `?` in the project path are the same problem with a subtler symptom:
    // they match, but they also match sibling directories the user never pointed at.
    #[test]
    fn a_star_in_the_project_path_does_not_match_siblings() -> Result<()> {
        let tmp = TempDir::new()?;
        let root = tmp.path().join("v*");

        write_package_json(&root, r#"{"name":"root","workspaces":["packages/*"]}"#)?;
        write_package_json(&root.join("packages/a"), r#"{"name":"a"}"#)?;
        // A sibling that an unescaped `v*` prefix would sweep in.
        write_package_json(
            &tmp.path().join("v2/packages/intruder"),
            r#"{"name":"intruder"}"#,
        )?;

        let detected = ProjectDetector::new(root.clone()).workspace()?.manifests;
        let paths: Vec<_> = detected.iter().map(|d| d.file.path.clone()).collect();
        assert_eq!(paths.len(), 2, "detected: {paths:?}");
        assert!(
            !paths.iter().any(|p| p.to_string_lossy().contains("v2")),
            "detected: {paths:?}"
        );
        Ok(())
    }

    /// The lock file governing the first manifest.
    fn lockfile(ws: &Workspace) -> &LockfileState {
        &ws.manifests[0].lockfile
    }

    // Ownership is per manifest: from the outer root, a member claimed by a
    // nested workspace with its own lock file is governed by that one, exactly
    // as when ncu is run inside the member.
    #[test]
    fn root_run_respects_a_nested_workspace_lockfile() -> Result<()> {
        let tmp = TempDir::new()?;
        let root = tmp.path();
        write_package_json(root, r#"{"name":"root","workspaces":["packages/**"]}"#)?;
        fs::write(root.join("package-lock.json"), "{}")?;
        write_package_json(
            &root.join("packages/group"),
            r#"{"name":"g","workspaces":["core"]}"#,
        )?;
        fs::write(root.join("packages/group/package-lock.json"), "{}")?;
        write_package_json(&root.join("packages/group/core"), r#"{"name":"core"}"#)?;

        let from_root = ProjectDetector::new(root.to_path_buf()).workspace()?;
        let core = from_root
            .manifests
            .iter()
            .find(|m| m.file.path.ends_with("group/core/package.json"))
            .expect("core detected");
        let LockfileState::Found { dir, .. } = &core.lockfile else {
            panic!("expected a lock file: {:?}", core.lockfile);
        };
        assert!(dir.ends_with("packages/group"), "governed by {dir:?}");

        let from_member = ProjectDetector::new(root.join("packages/group/core")).workspace()?;
        let LockfileState::Found {
            dir: member_dir, ..
        } = lockfile(&from_member)
        else {
            panic!("expected a lock file: {:?}", lockfile(&from_member));
        };
        assert_eq!(member_dir, dir);
        Ok(())
    }

    // An ancestor whose workspace file cannot be read might claim the project;
    // the answer is unknown, not "no lock file".
    #[test]
    fn an_unreadable_ancestor_config_makes_ownership_unknown() -> Result<()> {
        let tmp = TempDir::new()?;
        pnpm_workspace(tmp.path())?;
        fs::write(
            tmp.path().join("pnpm-workspace.yaml"),
            "packages: [unclosed\n",
        )?;
        fs::write(tmp.path().join("packages/core/pnpm-lock.yaml"), "x")?;

        let ws = ProjectDetector::new(tmp.path().join("packages/core")).workspace()?;
        assert!(matches!(lockfile(&ws), LockfileState::Unknown(_)));
        Ok(())
    }

    // A workspace root holding two managers' lock files may claim the member;
    // the member's own stray lock file does not get to win by default.
    #[test]
    fn an_ambiguous_ancestor_makes_ownership_unknown() -> Result<()> {
        let tmp = TempDir::new()?;
        let root = tmp.path();
        write_package_json(root, r#"{"name":"root","workspaces":["packages/*"]}"#)?;
        fs::write(root.join("package-lock.json"), "{}")?;
        fs::write(root.join("yarn.lock"), "")?;
        write_package_json(&root.join("packages/core"), r#"{"name":"core"}"#)?;
        fs::write(root.join("packages/core/package-lock.json"), "{}")?;

        let ws = ProjectDetector::new(root.join("packages/core")).workspace()?;
        assert!(matches!(lockfile(&ws), LockfileState::Unknown(_)));

        // Same with a root manifest that cannot be parsed.
        fs::write(root.join("package.json"), "{ not json")?;
        let ws = ProjectDetector::new(root.join("packages/core")).workspace()?;
        assert!(matches!(lockfile(&ws), LockfileState::Unknown(_)));
        Ok(())
    }

    // pnpm runs a member's own hooks too, so they block the floor baseline.
    #[test]
    fn a_member_pnpmfile_blocks_the_floor_baseline() -> Result<()> {
        let tmp = TempDir::new()?;
        pnpm_workspace(tmp.path())?;
        fs::write(
            tmp.path().join("pnpm-workspace.yaml"),
            "packages:\n  - packages/*\nsharedWorkspaceLockfile: false\n",
        )?;
        fs::write(tmp.path().join("packages/core/.pnpmfile.cjs"), "")?;

        let ws = ProjectDetector::new(tmp.path().join("packages/core")).workspace()?;
        assert!(matches!(lockfile(&ws), LockfileState::Unlocked(Err(_))));
        Ok(())
    }

    #[test]
    fn an_unreadable_pnpm_root_manifest_blocks_member_floors() -> Result<()> {
        let tmp = TempDir::new()?;
        let root = tmp.path();
        pnpm_workspace(root)?;
        fs::remove_file(root.join("pnpm-lock.yaml"))?;
        let detector = ProjectDetector::new(root.join("packages/core"));

        let ws = detector.workspace()?;
        assert!(matches!(lockfile(&ws), LockfileState::Unlocked(Ok(()))));

        for invalid in [b"{ not json".as_slice(), &[0xff]] {
            fs::write(root.join("package.json"), invalid)?;
            let ws = detector.workspace()?;
            assert!(matches!(
                lockfile(&ws),
                LockfileState::Unlocked(Err(reason))
                    if reason.message().contains("package.json could not be read")
            ));
        }
        Ok(())
    }

    #[test]
    fn an_unreadable_root_manifest_blocks_yarn_lock_lookup() -> Result<()> {
        let tmp = TempDir::new()?;
        write_package_json(tmp.path(), "{ not json")?;
        fs::write(tmp.path().join("yarn.lock"), "")?;

        let ws = ProjectDetector::new(tmp.path().to_path_buf()).workspace()?;
        assert!(matches!(
            lockfile(&ws),
            LockfileState::Unknown(reason) if reason.contains("package.json could not be read")
        ));
        Ok(())
    }

    #[test]
    fn an_unreadable_npmrc_makes_pnpm_lock_selection_unknown() -> Result<()> {
        let tmp = TempDir::new()?;
        let root = tmp.path();
        pnpm_workspace(root)?;
        fs::write(root.join(".npmrc"), [0xff])?;

        let detector = ProjectDetector::new(root.join("packages/core"));
        let ws = detector.workspace()?;
        assert!(matches!(
            lockfile(&ws),
            LockfileState::Unknown(reason) if reason.contains(".npmrc could not be read")
        ));

        fs::remove_file(root.join("pnpm-lock.yaml"))?;
        let ws = detector.workspace()?;
        assert!(matches!(
            lockfile(&ws),
            LockfileState::Unknown(reason) if reason.contains(".npmrc could not be read")
        ));
        Ok(())
    }

    // With no lock file, an unreadable .yarnrc.yml means the declared floor
    // cannot be trusted either.
    #[test]
    fn an_unreadable_yarnrc_blocks_the_floor_baseline() -> Result<()> {
        let tmp = TempDir::new()?;
        write_package_json(tmp.path(), r#"{"name":"root"}"#)?;
        fs::write(
            tmp.path().join(".yarnrc.yml"),
            "defaultProtocol: [unclosed\n",
        )?;

        let ws = ProjectDetector::new(tmp.path().to_path_buf()).workspace()?;
        assert!(matches!(lockfile(&ws), LockfileState::Unlocked(Err(_))));
        Ok(())
    }

    #[test]
    fn unlocked_yarn_default_protocol_controls_floor_and_registry() -> Result<()> {
        use check_updates_core::types::Source;

        let tmp = TempDir::new()?;
        let root = tmp.path();
        let detector = ProjectDetector::new(root.to_path_buf());
        for (manifest, protocol, redirected) in [
            (r#"{"name":"root"}"#, "workspace:", true),
            (r#"{"packageManager":"yarn@4.0.0"}"#, "workspace:", true),
            (r#"{"packageManager":"yarn@4.0.0"}"#, "npm:", false),
            (r#"{"packageManager":"npm@11.0.0"}"#, "workspace:", false),
        ] {
            write_package_json(root, manifest)?;
            fs::write(
                root.join(".yarnrc.yml"),
                format!("defaultProtocol: '{protocol}'\n"),
            )?;
            let ws = detector.workspace()?;
            let source = ws.manifests[0].registries.source("example");
            if redirected {
                assert!(matches!(
                    lockfile(&ws),
                    LockfileState::Unlocked(Err(UnknownReason::Redirected(reason)))
                        if reason.contains("defaultProtocol") && reason.contains(protocol)
                ));
                assert!(matches!(source, Source::AmbiguousRegistry));
            } else {
                assert!(matches!(lockfile(&ws), LockfileState::Unlocked(Ok(()))));
                assert!(matches!(source, Source::Npm));
            }
        }
        Ok(())
    }

    #[test]
    fn unlocked_yarn_classifies_registry_per_declaration() -> Result<()> {
        use crate::parsers::package_json::PackageJsonParser;
        use check_updates_core::types::Source;

        let tmp = TempDir::new()?;
        let root = tmp.path();
        write_package_json(
            root,
            r#"{
                "packageManager": "yarn@4.0.0",
                "dependencies": {"example": "^1", "alias": "npm:example@^1"},
                "devDependencies": {"example": "npm:example@^1"}
            }"#,
        )?;
        let detector = ProjectDetector::new(root.to_path_buf());
        let parser = PackageJsonParser::new();
        for (config, explicit_source) in [
            ("defaultProtocol: 'workspace:'\n", Source::Npm),
            (
                "defaultProtocol: 'workspace:'\nnpmRegistryServer: 'https://registry.example/'\n",
                Source::AlternateRegistry,
            ),
            ("defaultProtocol: [unclosed\n", Source::AmbiguousRegistry),
        ] {
            fs::write(root.join(".yarnrc.yml"), config)?;
            let ws = detector.workspace()?;
            let context = &ws.manifests[0];
            let (deps, unchecked) =
                parser.parse_with_registries(&context.file.path, &context.registries)?;
            assert!(unchecked.is_empty());
            assert_eq!(deps.len(), 3);
            for dep in deps {
                assert_eq!(dep.name, "example");
                if dep.manifest_key.is_some() || dep.section.as_deref() == Some("devDependencies") {
                    assert_eq!(dep.source, explicit_source);
                } else {
                    assert_eq!(dep.source, Source::AmbiguousRegistry);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn shrinkwrap_takes_precedence_over_package_lock() -> Result<()> {
        let tmp = TempDir::new()?;
        write_package_json(tmp.path(), r#"{"name":"root"}"#)?;
        fs::write(tmp.path().join("package-lock.json"), "{}")?;
        fs::write(tmp.path().join("npm-shrinkwrap.json"), "{}")?;

        let ws = ProjectDetector::new(tmp.path().to_path_buf()).workspace()?;
        let LockfileState::Found { path, .. } = lockfile(&ws) else {
            panic!("expected a lock file: {:?}", lockfile(&ws));
        };
        assert!(path.ends_with("npm-shrinkwrap.json"));
        Ok(())
    }

    // Run from the root, every member still gets its own lock file when pnpm
    // keeps per-project ones.
    #[test]
    fn root_run_uses_per_member_lockfiles_when_not_shared() -> Result<()> {
        let tmp = TempDir::new()?;
        pnpm_workspace(tmp.path())?;
        fs::write(
            tmp.path().join("pnpm-workspace.yaml"),
            "packages:\n  - packages/*\nsharedWorkspaceLockfile: false\n",
        )?;
        fs::write(tmp.path().join("packages/core/pnpm-lock.yaml"), "x")?;

        let ws = ProjectDetector::new(tmp.path().to_path_buf()).workspace()?;
        let core = ws
            .manifests
            .iter()
            .find(|m| m.file.path.ends_with("packages/core/package.json"))
            .expect("core detected");
        let LockfileState::Found { dir, .. } = &core.lockfile else {
            panic!("expected core's own lock file: {:?}", core.lockfile);
        };
        assert!(dir.ends_with("packages/core"));
        Ok(())
    }

    // A lock-less nested workspace declaration must not intercept a member
    // that the workspace above it installed.
    #[test]
    fn a_lockless_intermediate_workspace_does_not_hide_the_real_root() -> Result<()> {
        let tmp = TempDir::new()?;
        let root = tmp.path();
        write_package_json(root, r#"{"name":"root","workspaces":["group/*"]}"#)?;
        fs::write(root.join("package-lock.json"), "{}")?;
        write_package_json(&root.join("group"), r#"{"name":"g","workspaces":["*"]}"#)?;
        write_package_json(&root.join("group/core"), r#"{"name":"core"}"#)?;

        let ws = ProjectDetector::new(root.join("group/core")).workspace()?;
        let LockfileState::Found { dir, .. } = lockfile(&ws) else {
            panic!("expected the root lock file: {:?}", lockfile(&ws));
        };
        assert_eq!(dir, &std::path::absolute(root)?);
        Ok(())
    }

    #[test]
    fn an_unparsable_pnpm_workspace_yaml_is_unknown() -> Result<()> {
        let tmp = TempDir::new()?;
        pnpm_workspace(tmp.path())?;
        fs::write(
            tmp.path().join("pnpm-workspace.yaml"),
            "packages: [unclosed\n",
        )?;

        let ws = ProjectDetector::new(tmp.path().to_path_buf()).workspace()?;
        assert!(matches!(lockfile(&ws), LockfileState::Unknown(_)));
        assert!(!ws.diagnostics.is_empty());
        Ok(())
    }

    /// A pnpm workspace root, laid out like the one this was found on.
    fn pnpm_workspace(root: &Path) -> Result<()> {
        write_package_json(root, r#"{"name":"root"}"#)?;
        fs::write(
            root.join("pnpm-workspace.yaml"),
            "packages:\n  - packages/*\n  - '!packages/skip'\n",
        )?;
        fs::write(root.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n")?;
        write_package_json(&root.join("packages/core"), r#"{"name":"core"}"#)?;
        write_package_json(&root.join("packages/skip"), r#"{"name":"skip"}"#)?;
        Ok(())
    }

    // pnpm declares members in pnpm-workspace.yaml, which used to be ignored, so
    // a pnpm root checked only its own manifest.
    #[test]
    fn pnpm_workspace_yaml_declares_members_with_negations() -> Result<()> {
        let tmp = TempDir::new()?;
        pnpm_workspace(tmp.path())?;
        fs::write(
            tmp.path().join("pnpm-workspace.yaml"),
            "packages:\n  - 'packages/{core,skip}'\n  - '!packages/{skip,other}'\n  - packages/skip\n",
        )?;

        let detected = ProjectDetector::new(tmp.path().to_path_buf())
            .workspace()?
            .manifests;
        let paths: Vec<_> = detected.iter().map(|d| d.file.path.clone()).collect();
        assert_eq!(paths.len(), 2, "detected: {paths:?}");
        assert!(
            paths
                .iter()
                .any(|p| p.ends_with("packages/core/package.json"))
        );
        Ok(())
    }

    // Pointed at a member, the workspace root's lock file governs, and the
    // member is checked alone.
    #[test]
    fn a_member_is_governed_by_its_workspace_lockfile() -> Result<()> {
        let tmp = TempDir::new()?;
        pnpm_workspace(tmp.path())?;
        // A stale standalone lock file inside the member must not win.
        fs::write(tmp.path().join("packages/core/pnpm-lock.yaml"), "stale")?;

        let ws = ProjectDetector::new(tmp.path().join("packages/core")).workspace()?;
        assert_eq!(ws.manifests.len(), 1);
        let LockfileState::Found { path, dir, .. } = &lockfile(&ws) else {
            panic!("expected a lock file: {:?}", lockfile(&ws));
        };
        assert_eq!(
            path,
            &std::path::absolute(tmp.path().join("pnpm-lock.yaml"))?
        );
        assert_eq!(
            importer_key(dir, &tmp.path().join("packages/core")).as_deref(),
            Some("packages/core")
        );
        Ok(())
    }

    // pnpm reads membership from pnpm-workspace.yaml only; a package.json
    // `workspaces` field next to a pnpm lock file claims nothing.
    #[test]
    fn membership_follows_the_package_manager_of_the_lockfile() -> Result<()> {
        let tmp = TempDir::new()?;
        let root = tmp.path();
        write_package_json(root, r#"{"name":"root","workspaces":["packages/*"]}"#)?;
        fs::write(root.join("pnpm-workspace.yaml"), "packages:\n  - apps/*\n")?;
        fs::write(root.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n")?;
        write_package_json(&root.join("packages/core"), r#"{"name":"core"}"#)?;

        let ws = ProjectDetector::new(root.join("packages/core")).workspace()?;
        assert!(
            matches!(lockfile(&ws), LockfileState::Unlocked(_)),
            "the pnpm root does not own packages/core: {:?}",
            lockfile(&ws)
        );

        // And the reverse: a stray pnpm-workspace.yaml in a yarn repo does not
        // override package.json membership.
        fs::remove_file(root.join("pnpm-lock.yaml"))?;
        fs::write(root.join("yarn.lock"), "")?;
        let ws = ProjectDetector::new(root.join("packages/core")).workspace()?;
        assert!(matches!(
            lockfile(&ws),
            LockfileState::Found {
                kind: LockfileType::Yarn,
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn pnpm_lockfile_false_makes_the_lockfile_ineligible() -> Result<()> {
        let tmp = TempDir::new()?;
        pnpm_workspace(tmp.path())?;
        fs::write(
            tmp.path().join("pnpm-workspace.yaml"),
            "packages:\n  - packages/*\nlockfile: false\noverrides:\n  foo: 1.0.0\n",
        )?;

        let ws = ProjectDetector::new(tmp.path().to_path_buf()).workspace()?;
        assert!(
            !ws.diagnostics.is_empty(),
            "the ignored lock file is reported"
        );
        assert!(
            matches!(lockfile(&ws), LockfileState::Unlocked(Err(_))),
            "overrides make the floor untrustworthy"
        );
        Ok(())
    }

    #[test]
    fn pnpm_shared_lockfile_false_uses_the_members_own() -> Result<()> {
        let tmp = TempDir::new()?;
        pnpm_workspace(tmp.path())?;
        fs::write(
            tmp.path().join("pnpm-workspace.yaml"),
            "packages:\n  - packages/*\nsharedWorkspaceLockfile: false\n",
        )?;
        fs::write(tmp.path().join("packages/core/pnpm-lock.yaml"), "x")?;

        let ws = ProjectDetector::new(tmp.path().join("packages/core")).workspace()?;
        let LockfileState::Found { dir, .. } = &lockfile(&ws) else {
            panic!("expected a lock file: {:?}", lockfile(&ws));
        };
        assert_eq!(dir, &std::path::absolute(tmp.path().join("packages/core"))?);
        Ok(())
    }

    #[test]
    fn several_lockfiles_at_the_root_are_unknown() -> Result<()> {
        let tmp = TempDir::new()?;
        write_package_json(tmp.path(), r#"{"name":"root"}"#)?;
        fs::write(tmp.path().join("package-lock.json"), "{}")?;
        fs::write(tmp.path().join("yarn.lock"), "")?;

        let ws = ProjectDetector::new(tmp.path().to_path_buf()).workspace()?;
        assert!(matches!(lockfile(&ws), LockfileState::Unknown(_)));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn importer_key_refuses_a_path_through_a_symlink() -> Result<()> {
        let tmp = TempDir::new()?;
        let root = tmp.path().join("repo");
        fs::create_dir_all(root.join("packages/core"))?;
        fs::create_dir_all(tmp.path().join("elsewhere/core"))?;
        std::os::unix::fs::symlink(tmp.path().join("elsewhere"), root.join("link"))?;

        assert_eq!(
            importer_key(&root, &root.join("packages/core")).as_deref(),
            Some("packages/core")
        );
        assert_eq!(importer_key(&root, &root), Some(".".to_string()));
        // `link/../core` reaches elsewhere/core on disk but reads as repo/core.
        assert_eq!(importer_key(&root, &root.join("link/../core")), None);
        Ok(())
    }
}
