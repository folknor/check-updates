//! What is installed: which version did *this* declaration resolve to?
//!
//! Every lock format answers one exact question - "importer `k` declares local
//! key `L`; what did the lock file resolve that edge to?" - and nothing else.
//! There is deliberately no pool of "versions seen somewhere in the lock
//! file": a copy installed for another workspace member, another range, or
//! another package entirely is not evidence about this one, and borrowing it
//! is how a dependency got reported as up to date when its own resolution was
//! unknown.
//!
//! The work is split in two. Each format (one file per format) proves the
//! importer and the edge, then *reads* the record that edge resolved to into
//! an [`Origin`]: a registry release with whatever identity and registry
//! evidence the format records, another source, or a bundled copy. One
//! function, [`judge`], decides whether that origin is a public registry
//! release of the package being checked. Reading the record is per format;
//! judging it is not.
//!
//! The rule, shared by all formats: [`Ok`] is returned only when the format
//! proves both the dependency edge and the registry identity of what it
//! resolved to. Anything the format records that we do not model - a link, a
//! git or tarball source, an alias to a different package, a patched copy, a
//! resolution-rewriting feature - becomes an unknown with a reason, never a
//! guess. See `reference/resolution-principles.md`.

mod bun;
mod npm;
mod pnpm;
mod yarn;

use anyhow::{Context, Result};
use check_updates_core::installed::UnknownReason;
use check_updates_core::{Dependency, Installed, Version};
use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::detector::{LockfileState, Workspace, importer_key};
use bun::BunLock;
use npm::NpmLock;
use pnpm::PnpmLock;
use yarn::YarnLock;

/// The lock-file formats ncu reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockfileType {
    Npm,
    Pnpm,
    Yarn,
    Bun,
}

impl LockfileType {
    /// Every lock-file name ncu recognizes, with its format. `bun.lock` comes
    /// before `bun.lockb`: the text format is the readable one.
    pub const FILES: [(&'static str, LockfileType); 6] = [
        // npm gives the shrinkwrap precedence when both exist.
        ("npm-shrinkwrap.json", LockfileType::Npm),
        ("package-lock.json", LockfileType::Npm),
        ("pnpm-lock.yaml", LockfileType::Pnpm),
        ("yarn.lock", LockfileType::Yarn),
        ("bun.lock", LockfileType::Bun),
        ("bun.lockb", LockfileType::Bun),
    ];

    /// The command that installs from this lock file's package manager.
    pub fn install_command(self) -> &'static str {
        match self {
            LockfileType::Npm => "npm install",
            LockfileType::Pnpm => "pnpm install",
            LockfileType::Yarn => "yarn install",
            LockfileType::Bun => "bun install",
        }
    }
}

/// Facts about the governing project that change how a lock file must be read.
#[derive(Debug, Clone, Default)]
pub struct LockContext {
    /// The root package.json declares yarn `resolutions`.
    pub yarn_resolutions: bool,
    /// `.yarnrc.yml` sets `defaultProtocol` to something other than `npm:`.
    pub yarn_default_protocol: Option<String>,
    /// `.yarnrc.yml` exists but could not be read, so its settings are unknown.
    pub yarn_config_error: Option<String>,
}

// ---------------------------------------------------------------------------
// The entry point
// ---------------------------------------------------------------------------

/// The installed-version answer for every manifest of a run: each governing
/// lock file loaded once, however many manifests it governs.
pub struct Locks {
    sources: Vec<LockSource>,
    source_of: HashMap<PathBuf, usize>,
    /// Which groups each manifest declares each name in, or why that could
    /// not be read.
    declared: HashMap<PathBuf, Result<ManifestGroups, String>>,
}

/// Where installed versions come from for one manifest.
pub enum LockSource {
    /// A parsed lock file, with the directory importer keys are relative to.
    Index(LockIndex, PathBuf),
    /// The manifest's default declared or unknown baseline.
    Baseline(Installed),
}

impl Locks {
    /// Load the lock file the detector chose for each manifest. A lock that
    /// cannot be read makes every installed version it governs unknown -
    /// never an empty map, which is indistinguishable from "nothing
    /// installed". Returns one message per manifest that no lock governs.
    pub fn load(workspace: &Workspace) -> (Self, Vec<String>) {
        let mut sources: Vec<LockSource> = Vec::new();
        let mut source_of: HashMap<PathBuf, usize> = HashMap::new();
        let mut loaded: HashMap<PathBuf, usize> = HashMap::new();
        let mut unlocked = Vec::new();
        let mut declared = HashMap::new();
        for context in &workspace.manifests {
            let file = &context.file;
            declared.insert(file.path.clone(), ManifestGroups::read(&file.path));
            let index = match &context.lockfile {
                LockfileState::Found { path, kind, dir } => {
                    if let Some(&i) = loaded.get(path) {
                        i
                    } else {
                        let source = match LockIndex::load(path, *kind, &context.lock_context) {
                            Ok(index) => LockSource::Index(index, dir.clone()),
                            Err(e) => LockSource::Baseline(Installed::Unknown(
                                UnknownReason::UnreadableLock(format!("{e:#}")),
                            )),
                        };
                        sources.push(source);
                        loaded.insert(path.clone(), sources.len() - 1);
                        sources.len() - 1
                    }
                }
                LockfileState::Unlocked(redirection_check) => {
                    if redirection_check.is_ok() {
                        unlocked.push(format!(
                            "no lock file governs {}; using declared range floors where applicable",
                            file.path.display()
                        ));
                    }
                    sources.push(LockSource::Baseline(Installed::without_lock(
                        redirection_check.clone(),
                    )));
                    sources.len() - 1
                }
                LockfileState::Unknown(reason) => {
                    sources.push(LockSource::Baseline(Installed::Unknown(
                        UnknownReason::UnclearOwnership(reason.clone()),
                    )));
                    sources.len() - 1
                }
            };
            source_of.insert(file.path.clone(), index);
        }
        (
            Self {
                sources,
                source_of,
                declared,
            },
            unlocked,
        )
    }

    /// What `dep` resolved to, from the lock that governs its manifest.
    pub fn installed(&self, dep: &Dependency) -> Installed {
        let unread = Err("this manifest was not among the ones loaded".to_string());
        let declared = self.declared.get(&dep.source_file).unwrap_or(&unread);
        match self.source_of.get(&dep.source_file) {
            Some(&i) => self.sources[i].answer(dep, Some(declared)),
            None => Installed::Unknown(UnknownReason::UnclearOwnership(
                "no lock file was selected for this manifest".to_string(),
            )),
        }
    }
}

impl LockSource {
    /// Precedence: a lock-wide failure first, so it is reported on every row
    /// it governs; then the peer rule; then the lock or the declared floor.
    pub fn installed(&self, dep: &Dependency) -> Installed {
        self.answer(dep, None)
    }

    /// [`Self::installed`], with the manifest's group record when the caller
    /// already read it. A lock lookup needs it to tell whether this
    /// declaration is the one its package manager uses; without it the
    /// manifest is read here.
    fn answer(
        &self,
        dep: &Dependency,
        declared: Option<&Result<ManifestGroups, String>>,
    ) -> Installed {
        let section = dep.section.as_deref().unwrap_or("");
        let (index, lock_dir) = match self {
            LockSource::Baseline(Installed::Unknown(reason))
            | LockSource::Index(LockIndex::Opaque(reason), _) => {
                return Installed::Unknown(reason.clone());
            }
            _ if section == "peerDependencies" => return Installed::Unknown(peer()),
            LockSource::Baseline(installed) => return installed.clone(),
            LockSource::Index(index, dir) => (index, dir),
        };
        let Some(group) = Group::of_section(section) else {
            return Installed::Unknown(UnknownReason::UnsupportedResolution(format!(
                "ncu does not read installed versions for the {section:?} table"
            )));
        };
        let read;
        let declared = match declared {
            Some(declared) => declared,
            None => {
                read = ManifestGroups::read(&dep.source_file);
                &read
            }
        };
        let declared = match declared {
            Ok(groups) => groups,
            Err(e) => {
                return Installed::Unknown(UnknownReason::UnreadableLock(format!(
                    "could not read which dependency groups the manifest uses: {e}"
                )));
            }
        };

        let manifest_dir = dep
            .source_file
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let Some(importer) = importer_key(lock_dir, manifest_dir) else {
            return Installed::Unknown(UnknownReason::UnclearOwnership(
                "this package's directory could not be located in the lock file's workspace"
                    .to_string(),
            ));
        };

        // Lock files key edges by the name the manifest declares, which is
        // the alias for an `npm:` dependency, not the upstream name.
        let local_key = dep.manifest_key.as_deref().unwrap_or(&dep.name);
        let declared_in = declared.groups_of(local_key);
        if !declared_in[group as usize] {
            return Installed::Unknown(UnknownReason::UnclearOwnership(
                "package.json changed while ncu was reading it".to_string(),
            ));
        }
        let request = Request {
            importer: &importer,
            local_key,
            upstream: &dep.name,
            // ncu's parser keeps the specifier as written here.
            raw_spec: &dep.original_line,
            group,
            declared_in,
        };
        Installed::from(index.lookup(&request))
    }
}

// ---------------------------------------------------------------------------
// Dependency groups
// ---------------------------------------------------------------------------

/// A package.json table whose declarations install something. Peer ranges
/// constrain the consumer instead and are answered before any lock is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    Prod = 0,
    Optional = 1,
    Dev = 2,
}

impl Group {
    const ALL: [Group; 3] = [Group::Prod, Group::Optional, Group::Dev];

    /// The table's name in package.json, and in the npm, bun and pnpm locks
    /// that copy it.
    fn field(self) -> &'static str {
        match self {
            Group::Prod => "dependencies",
            Group::Optional => "optionalDependencies",
            Group::Dev => "devDependencies",
        }
    }

    fn of_section(section: &str) -> Option<Group> {
        Group::ALL.into_iter().find(|g| g.field() == section)
    }
}

/// How a package manager picks one declaration when a manifest names the
/// same package in several groups.
#[derive(Debug, Clone, Copy)]
enum Precedence {
    /// The last group in this order that declares the name wins.
    LastWins([Group; 3]),
    /// Not modelled: a name in more than one group cannot be answered.
    Unmodelled(&'static str),
}

/// npm's Arborist loads `dependencies`, `optionalDependencies`, then
/// `devDependencies`, each replacing the edge before it. Yarn berry folds
/// optional declarations into the production ones, then overlays dev.
const NPM_PRECEDENCE: Precedence = Precedence::LastWins([Group::Prod, Group::Optional, Group::Dev]);

/// pnpm merges dev, then production, then optional declarations, and records
/// the name only under the group that won.
const PNPM_PRECEDENCE: Precedence =
    Precedence::LastWins([Group::Dev, Group::Prod, Group::Optional]);

const BUN_PRECEDENCE: Precedence = Precedence::Unmodelled("bun");

impl Precedence {
    /// The group whose declaration takes effect, given which groups declare
    /// the name.
    fn effective(self, declared_in: [bool; 3]) -> Result<Option<Group>, UnknownReason> {
        match self {
            Precedence::LastWins(order) => {
                Ok(order.into_iter().rev().find(|g| declared_in[*g as usize]))
            }
            Precedence::Unmodelled(manager) => {
                let mut groups = Group::ALL.into_iter().filter(|g| declared_in[*g as usize]);
                let first = groups.next();
                if groups.next().is_some() {
                    return Err(UnknownReason::Ambiguous(format!(
                        "this name is declared in more than one dependency group, and ncu does not model which one {manager} uses"
                    )));
                }
                Ok(first)
            }
        }
    }
}

/// Which groups of one package.json declare each name. Read leniently: a
/// value that is not a string still declares the name, because it can still
/// shadow a declaration in another group; a table that is not an object
/// declares nothing.
#[derive(Debug, Default)]
pub struct ManifestGroups {
    groups: [std::collections::HashSet<String>; 3],
}

impl ManifestGroups {
    fn read(path: &Path) -> Result<Self, String> {
        let content = fs::read_to_string(path)
            .map_err(|e| format!("could not read {}: {e}", path.display()))?;
        let value: serde_json::Value = serde_json::from_str(&content)
            .map_err(|e| format!("could not parse {}: {e}", path.display()))?;
        let mut groups = Self::default();
        for group in Group::ALL {
            if let Some(table) = value.get(group.field()).and_then(|t| t.as_object()) {
                groups.groups[group as usize] = table.keys().cloned().collect();
            }
        }
        Ok(groups)
    }

    fn groups_of(&self, key: &str) -> [bool; 3] {
        Group::ALL.map(|g| self.groups[g as usize].contains(key))
    }
}

/// A peer range constrains what the consumer provides, even if this project
/// installs a copy of the same package for development.
fn peer() -> UnknownReason {
    UnknownReason::UnsupportedResolution(
        "the peer range constrains what the consumer provides".to_string(),
    )
}

// ---------------------------------------------------------------------------
// One lock file
// ---------------------------------------------------------------------------

/// One dependency edge to look up.
#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    /// Importer directory relative to the lock file's directory, forward
    /// slashes, `"."` for the lock file's own project.
    pub importer: &'a str,
    /// The key the manifest declares the dependency under. Differs from
    /// `upstream` for an `npm:` alias.
    pub local_key: &'a str,
    /// Registry name the dependency is checked against.
    pub upstream: &'a str,
    /// The specifier exactly as written in package.json.
    pub raw_spec: &'a str,
    /// The package.json table the declaration is in.
    pub group: Group,
    /// Every group of the same manifest that declares `local_key`, indexed
    /// by [`Group`]; `group` is always among them.
    pub declared_in: [bool; 3],
}

impl Request<'_> {
    /// The manifest side of the edge proof: this declaration must be the one
    /// its package manager uses. A shadowed declaration resolved to nothing
    /// of its own, and reinstalling does not change that.
    fn check_effective(&self, precedence: Precedence) -> Result<(), UnknownReason> {
        match precedence.effective(self.declared_in)? {
            Some(group) if group != self.group => {
                Err(UnknownReason::UnsupportedResolution(format!(
                    "the {} declaration of this name takes precedence over this one",
                    group.field()
                )))
            }
            _ => Ok(()),
        }
    }
}

/// What the lock file says about one dependency edge.
pub type Resolution = Result<Version, UnknownReason>;

/// A parsed lock file.
pub enum LockIndex {
    Pnpm(PnpmLock),
    Npm(NpmLock),
    Yarn(YarnLock),
    Bun(BunLock),
    /// A lock file that exists but answers nothing, with the reason.
    Opaque(UnknownReason),
}

impl LockIndex {
    pub fn load(path: &Path, kind: LockfileType, context: &LockContext) -> Result<Self> {
        if kind == LockfileType::Bun && path.extension().is_some_and(|ext| ext == "lockb") {
            return Ok(LockIndex::Opaque(UnknownReason::UnreadableLock(format!(
                "{} is bun's binary lock file, which ncu cannot read; run `bun install --save-text-lockfile` to produce bun.lock",
                path.display()
            ))));
        }

        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read {}", path.display()))?;
        let parse_err = || format!("Failed to parse {}", path.display());

        Ok(match kind {
            LockfileType::Pnpm => {
                LockIndex::Pnpm(PnpmLock::parse(&content).with_context(parse_err)?)
            }
            LockfileType::Npm => match NpmLock::parse(&content).with_context(parse_err)? {
                Ok(lock) => LockIndex::Npm(lock),
                Err(reason) => LockIndex::Opaque(reason),
            },
            LockfileType::Bun => LockIndex::Bun(BunLock::parse(&content).with_context(parse_err)?),
            LockfileType::Yarn => match YarnLock::parse(&content, context) {
                Ok(lock) => LockIndex::Yarn(lock),
                Err(reason) => LockIndex::Opaque(reason),
            },
        })
    }

    /// The format's own answer for one edge. The run-wide policy (lock-wide
    /// failures, then peers) is [`LockSource::installed`]'s.
    fn lookup(&self, request: &Request<'_>) -> Resolution {
        match self {
            LockIndex::Pnpm(lock) => lock.lookup(request),
            LockIndex::Npm(lock) => lock.lookup(request),
            LockIndex::Yarn(lock) => lock.lookup(request),
            LockIndex::Bun(lock) => lock.lookup(request),
            LockIndex::Opaque(reason) => Err(reason.clone()),
        }
    }
}

// ---------------------------------------------------------------------------
// Judging a lock record
// ---------------------------------------------------------------------------

/// What a lock record says an edge resolved to, before any judgment.
#[derive(Debug)]
enum Origin<'a> {
    /// A registry-style record: a package and a version, with whatever
    /// evidence of which registry served it the format keeps.
    Registry {
        /// The package the record installed. A record that only sits under
        /// an install key names the package of that key: npm writes `name`
        /// only for an alias, and pnpm and yarn spell an alias out in the
        /// version or locator.
        name: &'a str,
        version: Option<&'a str>,
        evidence: Evidence<'a>,
    },
    /// A link, path, git, URL, workspace or patched copy.
    Source(String),
    /// A copy shipped inside its parent's tarball; its version is
    /// informational and says nothing about a registry release.
    Bundled,
}

/// Evidence of the registry that served a record.
#[derive(Debug)]
enum Evidence<'a> {
    None,
    /// A tarball URL (npm `resolved`, a pnpm package record's `tarball`, the
    /// URL in a bun registry tuple).
    Tarball(&'a str),
}

/// Decide whether `origin` is a public registry release of `upstream`.
///
/// Order: sources and bundled copies are never releases; registry evidence is
/// checked before identity, so a foreign registry is reported as such rather
/// than as an alias; the name before the version, so an alias is reported as
/// one even when its version is missing.
fn judge(origin: Origin<'_>, upstream: &str) -> Resolution {
    let (name, version, evidence) = match origin {
        Origin::Source(source) => return other_source(source),
        Origin::Bundled => {
            return Err(UnknownReason::OtherSource(
                "the installed copy is bundled inside another package".to_string(),
            ));
        }
        Origin::Registry {
            name,
            version,
            evidence,
        } => (name, version, evidence),
    };
    // `Some` when a public tarball of `upstream` was recorded; inside it, the
    // release its file name spells, when it spells one.
    let tarball = match evidence {
        Evidence::None => None,
        Evidence::Tarball(url) => Some(check_registry_tarball(url, upstream)?),
    };
    if name != upstream {
        return other_source(format!("alias of {name}"));
    }
    let Some(version) = version else {
        return unreadable_version("<no version>".to_string());
    };
    if is_source(version) {
        return other_source(version.to_string());
    }
    if let Some(file_version) = tarball
        && file_version.as_deref() != Some(version)
    {
        return Err(UnknownReason::UnreadableEntry(format!(
            "the lock file's tarball does not match its recorded version {version:?}"
        )));
    }
    classify_version(version)
}

/// Check a tarball URL. `Ok` only for a public registry tarball of exactly
/// `upstream` (`/<upstream>/-/<file>`), carrying the release the file name
/// spells (`<basename>-<version>.tgz`), if it spells one.
pub(crate) fn check_registry_tarball(
    resolved: &str,
    upstream: &str,
) -> Result<Option<String>, UnknownReason> {
    if let Ok(url) = url::Url::parse(resolved)
        && matches!(url.scheme(), "http" | "https")
    {
        let public = crate::npm::is_public_registry_host(&url);
        let package_dir = format!("/{upstream}/-/");
        if public && let Some(file) = url.path().strip_prefix(&package_dir) {
            let basename = upstream.rsplit('/').next().unwrap_or(upstream);
            let release = file
                .strip_prefix(basename)
                .and_then(|rest| rest.strip_prefix('-'))
                .and_then(|rest| rest.strip_suffix(".tgz"))
                .map(str::to_string);
            return Ok(release);
        }
        if !public && (url.path().contains(&package_dir) || !url.path().contains("/-/")) {
            // A third-party host can be a public mirror or a different registry.
            // The tarball spelling by itself cannot prove which package owns it.
            return Err(UnknownReason::UnverifiedRegistry(
                "lock file tarball is outside the known public npm endpoints".to_string(),
            ));
        }
    }
    Err(UnknownReason::OtherSource(
        "lock file resolves it to a tarball or reference whose package identity could not be established"
            .to_string(),
    ))
}

/// Classify a version a lock file recorded, after any format-specific prefix
/// and suffix has been removed: a registry release, or a source.
fn classify_version(raw: &str) -> Resolution {
    if is_source(raw) {
        return other_source(raw.to_string());
    }
    if !is_npm_release(raw) {
        return unreadable_version(raw.to_string());
    }
    Version::from_str(raw).or_else(|_| unreadable_version(raw.to_string()))
}

/// Exact npm release syntax: `MAJOR.MINOR.PATCH`, optional `-prerelease` and
/// `+build`. The shared [`Version`] parser also accepts partial versions and
/// Python forms (`1!2.0.0`), neither of which a lock file records for a
/// registry release.
fn is_npm_release(raw: &str) -> bool {
    let numeric = |part: &str| {
        !part.is_empty()
            && part.bytes().all(|b| b.is_ascii_digit())
            && (part.len() == 1 || !part.starts_with('0'))
    };
    let identifier = |part: &str| {
        !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    let (public, build) = match raw.split_once('+') {
        Some((public, build)) => (public, Some(build)),
        None => (raw, None),
    };
    let (release, prerelease) = match public.split_once('-') {
        Some((release, prerelease)) => (release, Some(prerelease)),
        None => (public, None),
    };
    let mut parts = release.split('.');
    let three = parts.by_ref().take(3).filter(|part| numeric(part)).count() == 3;
    three
        && parts.next().is_none()
        && prerelease.is_none_or(|pre| {
            pre.split('.').all(|part| {
                identifier(part) && (!part.bytes().all(|b| b.is_ascii_digit()) || numeric(part))
            })
        })
        && build.is_none_or(|build| build.split('.').all(identifier))
}

/// Source syntax shared by the formats: protocols, URLs and paths. Matched
/// explicitly so an unknown or corrupt value still reaches "unreadable".
fn is_source(raw: &str) -> bool {
    const PREFIXES: [&str; 10] = [
        "link:",
        "file:",
        "workspace:",
        "portal:",
        "patch:",
        "github:",
        "git+",
        "git:",
        "http://",
        "https://",
    ];
    PREFIXES.iter().any(|p| raw.starts_with(p)) || raw.starts_with('.') || raw.starts_with('/')
}

/// Strip a pnpm/bun peer-dependency suffix: `1.2.3(react@18.0.0)` -> `1.2.3`.
fn strip_peer_suffix(raw: &str) -> &str {
    raw.split('(').next().unwrap_or(raw)
}

/// The edges an importer declares, as npm and bun record them.
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct DeclaredEdges {
    dependencies: HashMap<String, String>,
    dev_dependencies: HashMap<String, String>,
    optional_dependencies: HashMap<String, String>,
    #[serde(rename = "peerDependencies")]
    _peer_dependencies: HashMap<String, String>,
}

impl DeclaredEdges {
    fn group(&self, group: Group) -> &HashMap<String, String> {
        match group {
            Group::Prod => &self.dependencies,
            Group::Optional => &self.optional_dependencies,
            Group::Dev => &self.dev_dependencies,
        }
    }

    /// Check that this declaration takes effect in the manifest and that the
    /// importer recorded it, as the declaration that took effect then, under
    /// its current group and range. npm and bun copy the manifest's groups
    /// into the importer record, so the same precedence applies to both
    /// sides. Specs are trimmed on both sides: the record copies the
    /// manifest value.
    fn check(&self, request: &Request<'_>, precedence: Precedence) -> Result<(), UnknownReason> {
        request.check_effective(precedence)?;
        let recorded_in = Group::ALL.map(|g| self.group(g).contains_key(request.local_key));
        match precedence.effective(recorded_in)? {
            None => Err(edge_missing_reason()),
            Some(group) if group != request.group => Err(other_group_reason(group, request)),
            Some(group) => {
                let spec = &self.group(group)[request.local_key];
                if spec.trim() == request.raw_spec.trim() {
                    Ok(())
                } else {
                    Err(stale_reason())
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Reasons
// ---------------------------------------------------------------------------

/// The lock file recorded this edge under a different specifier than the
/// manifest now declares, so its resolution belongs to the old declaration.
fn stale_reason() -> UnknownReason {
    UnknownReason::Stale(
        "the lock file was written for a different range of this dependency; run an install"
            .to_string(),
    )
}

/// The lock file's effective declaration of the name is in another group
/// than the manifest's: the lock was written for a different manifest.
fn other_group_reason(recorded: Group, request: &Request<'_>) -> UnknownReason {
    UnknownReason::Stale(format!(
        "the lock file records this dependency under {}, not {}; run an install",
        recorded.field(),
        request.group.field()
    ))
}

fn edge_missing_reason() -> UnknownReason {
    UnknownReason::EdgeMissing("not in the lock file; run an install".to_string())
}

fn stale() -> Resolution {
    Err(stale_reason())
}

fn edge_missing() -> Resolution {
    Err(edge_missing_reason())
}

fn other_source(source: impl std::fmt::Display) -> Resolution {
    Err(UnknownReason::OtherSource(format!(
        "lock file resolves it to a non-registry source ({source})"
    )))
}

fn unreadable_version(raw: impl std::fmt::Debug) -> Resolution {
    Err(UnknownReason::UnreadableEntry(format!(
        "lock file version {raw:?} could not be read"
    )))
}

fn consumer_missing() -> Resolution {
    Err(UnknownReason::ConsumerMissing(
        "the lock file has no entry for this package's directory; run an install".to_string(),
    ))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    pub(crate) fn load(suffix: &str, kind: LockfileType, body: &str) -> LockIndex {
        load_with(suffix, kind, body, &LockContext::default())
    }

    pub(crate) fn load_with(
        suffix: &str,
        kind: LockfileType,
        body: &str,
        ctx: &LockContext,
    ) -> LockIndex {
        let mut file = NamedTempFile::with_suffix(suffix).unwrap();
        write!(file, "{body}").unwrap();
        LockIndex::load(file.path(), kind, ctx).unwrap()
    }

    pub(crate) fn assert_lock_load_error(suffix: &str, kind: LockfileType, body: &str) {
        let mut file = NamedTempFile::with_suffix(suffix).unwrap();
        write!(file, "{body}").unwrap();
        assert!(
            LockIndex::load(file.path(), kind, &LockContext::default()).is_err(),
            "accepted {body}"
        );
    }

    pub(crate) fn req<'a>(importer: &'a str, key: &'a str, raw_spec: &'a str) -> Request<'a> {
        Request {
            importer,
            local_key: key,
            upstream: key,
            raw_spec,
            group: Group::Prod,
            declared_in: [true, false, false],
        }
    }

    /// `req` for a declaration in `group`, with the manifest also declaring
    /// the name in `others`.
    pub(crate) fn req_in<'a>(
        importer: &'a str,
        key: &'a str,
        raw_spec: &'a str,
        group: Group,
        others: &[Group],
    ) -> Request<'a> {
        let mut request = req(importer, key, raw_spec);
        request.group = group;
        request.declared_in = Group::ALL.map(|g| g == group || others.contains(&g));
        request
    }

    pub(crate) fn resolved(v: &str) -> Resolution {
        Version::from_str(v).map_err(|e| UnknownReason::UnreadableEntry(e.to_string()))
    }

    // A lock entry written for an older range belongs to that range.
    #[test]
    fn a_changed_declaration_does_not_inherit_the_old_resolution() {
        let pnpm = load(".yaml", LockfileType::Pnpm, pnpm::tests::PNPM_WORKSPACE);
        assert_eq!(
            pnpm.lookup(&req("packages/core", "marked", "^19.0.0")),
            stale()
        );
        let npm = load(".json", LockfileType::Npm, npm::tests::NPM_WORKSPACE);
        assert_eq!(npm.lookup(&req("packages/a", "lodash", "^5.0.0")), stale());
        // pnpm: an edge that became an alias is stale, not a version of foo.
        let mut alias = req("packages/core", "marked", "npm:foo@^18.0.13");
        alias.upstream = "foo";
        assert_eq!(pnpm.lookup(&alias), stale());
    }

    // Through the run's entry point, which owns the peer rule. The lock sits
    // in the test's working directory, the manifest's importer `.`.
    #[test]
    fn a_dev_install_cannot_supply_the_peer_declaration() {
        let installed = |lock, section: &str, spec| {
            let mut declared = ManifestGroups::default();
            if let Some(group) = Group::of_section(section) {
                declared.groups[group as usize].insert("react".to_string());
            }
            LockSource::Index(lock, PathBuf::from("."))
                .answer(&dependency(section, spec), Some(&Ok(declared)))
        };
        let locks = || {
            [
                load(
                    ".yaml",
                    LockfileType::Pnpm,
                    "lockfileVersion: '9.0'\ndevDependencies:\n  react:\n    specifier: ^18.2.0\n    version: 18.2.0\npackages:\n  react@18.2.0:\n    resolution: {integrity: sha512-test}\nsnapshots:\n  react@18.2.0: {}\n",
                ),
                load(
                    ".json",
                    LockfileType::Npm,
                    r#"{"lockfileVersion":3,"packages":{
                        "":{"devDependencies":{"react":"^18.2.0"},"peerDependencies":{"react":">=17"}},
                        "node_modules/react":{"version":"18.2.0"}
                    }}"#,
                ),
                load(
                    ".lock",
                    LockfileType::Bun,
                    r#"{"lockfileVersion":1,"workspaces":{
                        "":{"devDependencies":{"react":"^18.2.0"},"peerDependencies":{"react":">=17"}}
                    },"packages":{"react":["react@18.2.0","",{},"sha512-test"]}}"#,
                ),
                // A peer range is not a yarn resolution request either:
                // `react@npm:>=17` belongs to whatever transitive dependency
                // asked.
                load(
                    ".lock",
                    LockfileType::Yarn,
                    "__metadata:\n  version: 8\n\n\
\"app@workspace:.\":\n  version: 0.0.0-use.local\n  resolution: \"app@workspace:.\"\n  dependencies:\n    react: \"npm:^18.2.0\"\n  peerDependencies:\n    react: \">=17\"\n\n\
\"react@npm:>=17, react@npm:^18.2.0\":\n  version: 18.2.0\n  resolution: \"react@npm:18.2.0\"\n",
                ),
            ]
        };
        for lock in locks() {
            assert!(matches!(
                installed(lock, "peerDependencies", ">=17"),
                Installed::Unknown(UnknownReason::UnsupportedResolution(_))
            ));
        }
        for lock in locks() {
            assert_eq!(
                installed(lock, "devDependencies", "^18.2.0")
                    .version()
                    .map(ToString::to_string),
                Some("18.2.0".to_string())
            );
        }
    }

    #[test]
    fn valid_empty_json_locks_still_report_missing_edges() {
        let npm = load(
            ".json",
            LockfileType::Npm,
            r#"{"lockfileVersion":3,"packages":{"":{}}}"#,
        );
        let bun = load(
            ".lock",
            LockfileType::Bun,
            r#"{"lockfileVersion":2,"workspaces":{"":{}}}"#,
        );
        for lock in [npm, bun] {
            assert_eq!(lock.lookup(&req(".", "a", "^1")), edge_missing());
        }
    }

    fn dependency(section: &str, spec: &str) -> Dependency {
        Dependency {
            name: "react".to_string(),
            version_spec: check_updates_core::VersionSpec::parse(spec).expect("valid npm range"),
            source_file: PathBuf::from("package.json"),
            line_number: None,
            location: None,
            original_line: spec.to_string(),
            manifest_key: None,
            section: Some(section.to_string()),
            source: check_updates_core::types::Source::Npm,
        }
    }

    #[test]
    fn no_lock_baseline_does_not_use_a_peer_range_floor() {
        let source = LockSource::Baseline(Installed::without_lock(Ok(())));
        assert!(matches!(
            source.installed(&dependency("peerDependencies", "^18.0.0")),
            Installed::Unknown(UnknownReason::UnsupportedResolution(_))
        ));
        assert!(matches!(
            source.installed(&dependency("devDependencies", "^18.0.0")),
            Installed::Declared(_)
        ));
    }

    // A broken or unreadable lock is reported on every row it governs, peer
    // rows included, so a peer-only manifest does not hide it.
    #[test]
    fn a_lock_wide_failure_outranks_the_peer_rule() {
        let unreadable = UnknownReason::UnreadableLock("broken".to_string());
        for source in [
            LockSource::Baseline(Installed::Unknown(unreadable.clone())),
            LockSource::Index(LockIndex::Opaque(unreadable.clone()), PathBuf::from(".")),
        ] {
            assert!(matches!(
                source.installed(&dependency("peerDependencies", "^18.0.0")),
                Installed::Unknown(UnknownReason::UnreadableLock(_))
            ));
        }
    }

    #[test]
    fn only_exact_npm_releases_are_versions() {
        for good in [
            "0.0.0",
            "1.2.3",
            "10.20.30",
            "1.2.3-rc.1",
            "1.2.3-0",
            "1.2.3+b.1",
            "1.2.3-x-y+z",
        ] {
            assert!(is_npm_release(good), "{good}");
        }
        for bad in [
            "1.2",
            "1",
            "01.2.3",
            "1.02.3",
            "1.2.3.4",
            "1.2.3-01",
            "1.2.3-",
            "1.2.3+",
            "1.2.3+a..b",
            "1!2.0.0",
            "1.2.3a1",
            "v1.2.3",
            "",
        ] {
            assert!(!is_npm_release(bad), "{bad}");
        }
    }

    #[test]
    fn a_tarball_proves_only_its_own_package_and_release() {
        let named = |name, url| Origin::Registry {
            name,
            version: Some("1.2.3"),
            evidence: Evidence::Tarball(url),
        };
        let tarball = |url| named("foo", url);
        assert_eq!(
            judge(
                tarball("https://registry.npmjs.org/foo/-/foo-1.2.3.tgz"),
                "foo"
            ),
            resolved("1.2.3")
        );
        assert_eq!(
            judge(
                named(
                    "@s/foo",
                    "https://registry.yarnpkg.com/@s/foo/-/foo-1.2.3.tgz#sha1"
                ),
                "@s/foo"
            ),
            resolved("1.2.3")
        );
        // A scoped package's path contains `/foo/-/`, but it is not foo.
        assert!(matches!(
            judge(
                tarball("https://registry.npmjs.org/@s/foo/-/foo-1.2.3.tgz"),
                "foo"
            ),
            Err(UnknownReason::OtherSource(_))
        ));
        // The file name spells another release than the record.
        assert!(matches!(
            judge(
                tarball("https://registry.npmjs.org/foo/-/foo-9.0.0.tgz"),
                "foo"
            ),
            Err(UnknownReason::UnreadableEntry(_))
        ));
        assert!(matches!(
            judge(tarball("https://mirror.example/foo/-/foo-1.2.3.tgz"), "foo"),
            Err(UnknownReason::UnverifiedRegistry(_))
        ));
    }
}
