//! Lock-file lookup: which version did *this* declaration resolve to?
//!
//! Every format answers one exact question - "importer `k` declares local key
//! `L`; what did the lock file resolve that edge to?" - and nothing else. There
//! is deliberately no pool of "versions seen somewhere in the lock file": a copy
//! installed for another workspace member, another range, or another package
//! entirely is not evidence about this one, and borrowing it is how a
//! dependency got reported as up to date when its own resolution was unknown.
//!
//! The rule, shared by all formats: [`Ok`] is returned only
//! when the format proves both the dependency edge and the registry identity
//! of what it resolved to. Anything the format records that we do not model -
//! a link, a git or tarball source, an alias to a different package, a
//! resolution-rewriting feature - becomes a non-`Resolved` state with a
//! reason, never a guess. See `reference/resolution-principles.md`.

use anyhow::{Context, Result};
use check_updates_core::Version;
use check_updates_core::installed::UnknownReason;
use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::str::FromStr;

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
    pub section: &'a str,
}

/// The lock file recorded this edge under a different specifier than the
/// manifest now declares, so its resolution belongs to the old declaration.
fn stale() -> Resolution {
    Err(UnknownReason::Stale(
        "the lock file was written for a different range of this dependency; run an install"
            .to_string(),
    ))
}

/// What the lock file says about one dependency edge.
pub type Resolution = Result<Version, UnknownReason>;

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

fn edge_missing() -> Resolution {
    Err(UnknownReason::EdgeMissing(
        "not in the lock file; run an install".to_string(),
    ))
}

/// A parsed lock file, ready for [`LockIndex::lookup`].
pub enum LockIndex {
    Pnpm(PnpmLock),
    Npm(NpmLock),
    Yarn(YarnLock),
    Bun(BunLock),
    /// A lock file that exists but answers nothing, with the reason.
    Opaque(UnknownReason),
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
            LockfileType::Npm => LockIndex::Npm(NpmLock::parse(&content).with_context(parse_err)?),
            LockfileType::Bun => LockIndex::Bun(BunLock::parse(&content).with_context(parse_err)?),
            LockfileType::Yarn => match YarnLock::parse(&content, context) {
                Ok(lock) => LockIndex::Yarn(lock),
                Err(reason) => LockIndex::Opaque(reason),
            },
        })
    }

    pub fn lookup(&self, request: &Request<'_>) -> Resolution {
        // A peer range constrains the consumer, even if this project installs
        // a copy of the same package for development.
        if request.section == "peerDependencies" {
            return Err(UnknownReason::UnsupportedResolution(
                "the peer range constrains what the consumer provides".to_string(),
            ));
        }
        match self {
            LockIndex::Pnpm(lock) => lock.lookup(request),
            LockIndex::Npm(lock) => lock.lookup(request),
            LockIndex::Yarn(lock) => lock.lookup(request),
            LockIndex::Bun(lock) => lock.lookup(request),
            LockIndex::Opaque(reason) => Err(reason.clone()),
        }
    }
}

/// Classify a version string that a lock file recorded for an edge, after any
/// format-specific prefix has been removed: a registry semver, or a source.
fn classify_version(raw: &str) -> Resolution {
    if is_source(raw) {
        return other_source(raw.to_string());
    }
    match Version::from_str(raw) {
        Ok(version) => Ok(version),
        Err(_) => unreadable_version(raw.to_string()),
    }
}

/// Source syntax shared by the formats: protocols, URLs and paths. Matched
/// explicitly so an unknown or corrupt value still reaches `Unreadable`.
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

/// Split `name@rest`, where `name` may be scoped (`@scope/name@rest`).
fn split_name(descriptor: &str) -> Option<(&str, &str)> {
    let start = usize::from(descriptor.starts_with('@'));
    let at = descriptor[start..].find('@')? + start;
    Some((&descriptor[..at], &descriptor[at + 1..]))
}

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
    /// Check that the importer recorded the declaration under its current range.
    fn check(&self, request: &Request<'_>) -> Result<(), UnknownReason> {
        let mut declared = false;
        for edges in [
            &self.dependencies,
            &self.dev_dependencies,
            &self.optional_dependencies,
        ] {
            if let Some(spec) = edges.get(request.local_key) {
                declared = true;
                if spec.trim() == request.raw_spec.trim() {
                    return Ok(());
                }
            }
        }
        if declared {
            stale().map(|_| ())
        } else {
            edge_missing().map(|_| ())
        }
    }
}

/// Strip a pnpm/bun peer-dependency suffix: `1.2.3(react@18.0.0)` -> `1.2.3`.
fn strip_peer_suffix(raw: &str) -> &str {
    raw.split('(').next().unwrap_or(raw)
}

// ---------------------------------------------------------------------------
// pnpm
// ---------------------------------------------------------------------------

/// `pnpm-lock.yaml`. `importers[k]` records every declared edge of importer
/// `k` with the version it resolved to, which is exactly the question asked.
/// Pre-workspace lock files keep the root's edges at the top level instead,
/// which is read as importer `"."`. The importer version alone does not
/// identify which registry served it. Project registry selectors supply that
/// evidence for pnpm; package-level tarball metadata is not interpreted here.
pub struct PnpmLock {
    importers: HashMap<String, HashMap<String, PnpmEdge>>,
    legacy_paths: bool,
}

struct PnpmEdge {
    /// Newer formats store this inline; v5 stores it in a separate map.
    specifier: Option<String>,
    version: String,
}

impl PnpmLock {
    const FIELDS: [&'static str; 3] = ["dependencies", "devDependencies", "optionalDependencies"];

    fn parse(content: &str) -> Result<Self> {
        let parsed: serde_yaml::Value = serde_yaml::from_str(content)?;
        let mut importers = HashMap::new();

        match parsed.get("importers").and_then(|v| v.as_mapping()) {
            Some(map) => {
                for (key, importer) in map {
                    if let Some(key) = key.as_str() {
                        importers.insert(key.to_string(), Self::edges(importer));
                    }
                }
            }
            None => {
                importers.insert(".".to_string(), Self::edges(&parsed));
            }
        }
        let legacy_paths = match parsed.get("lockfileVersion") {
            Some(serde_yaml::Value::Number(version)) => {
                matches!(version.to_string().split('.').next(), Some("5" | "6"))
            }
            Some(serde_yaml::Value::String(version)) => {
                matches!(version.split('.').next(), Some("5" | "6"))
            }
            _ => false,
        };
        Ok(Self {
            importers,
            legacy_paths,
        })
    }

    fn edges(importer: &serde_yaml::Value) -> HashMap<String, PnpmEdge> {
        let mut edges = HashMap::new();
        // In v5 the declared specifiers live in a separate map beside the
        // edges rather than inline in each one.
        let specifiers = importer.get("specifiers").and_then(|v| v.as_mapping());
        for field in Self::FIELDS {
            let Some(map) = importer.get(field).and_then(|v| v.as_mapping()) else {
                continue;
            };
            for (name, entry) in map {
                let Some(name) = name.as_str() else { continue };
                // v6/v9: { specifier, version }; v5: a bare version string.
                let version = entry
                    .get("version")
                    .and_then(|v| v.as_str())
                    .or_else(|| entry.as_str());
                if let Some(version) = version {
                    let specifier = entry
                        .get("specifier")
                        .and_then(|v| v.as_str())
                        .or_else(|| {
                            specifiers?
                                .get(serde_yaml::Value::from(name))
                                .and_then(|v| v.as_str())
                        })
                        .map(str::to_string);
                    edges.insert(
                        name.to_string(),
                        PnpmEdge {
                            specifier,
                            version: version.to_string(),
                        },
                    );
                }
            }
        }
        edges
    }

    fn lookup(&self, request: &Request<'_>) -> Resolution {
        let Some(edges) = self.importers.get(request.importer) else {
            return consumer_missing();
        };
        let Some(edge) = edges.get(request.local_key) else {
            return edge_missing();
        };
        // Without the declared specifier there is no proof the edge belongs to
        // the current declaration rather than an older one.
        match edge.specifier.as_deref() {
            Some(s) if s == request.raw_spec.trim() => {}
            Some(_) => return stale(),
            None => {
                return Err(UnknownReason::UnsupportedResolution(
                    "the lock file does not record which range this edge was resolved for"
                        .to_string(),
                ));
            }
        }
        let raw = strip_peer_suffix(&edge.version);
        if let Some(path) = raw.strip_prefix('/')
            && self.legacy_paths
        {
            // Registry-relative locators use /name/version in v5 and
            // /name@version in v6. Require a package name and semver before
            // interpreting a leading slash as anything other than a path.
            let locator = path
                .rsplit_once('/')
                .filter(|(name, _)| valid_pnpm_name(name))
                .or_else(|| split_name(path));
            if let Some((name, version)) = locator
                && valid_pnpm_name(name)
                && let Some(version) = legacy_pnpm_version(strip_legacy_peer_suffix(version))
            {
                return pnpm_alias(name, request, Ok(version));
            }
        }
        if is_source(raw) {
            return other_source(raw.to_string());
        }
        // Check a bare legacy peer suffix before treating its @ as the
        // separator in an alias. Underscores in package names are valid.
        let bare = if self.legacy_paths {
            strip_legacy_peer_suffix(raw)
        } else {
            raw
        };
        if bare != raw {
            return pnpm_alias(request.local_key, request, classify_version(bare));
        }
        if let Some((name, version)) = split_name(raw) {
            return pnpm_alias(name, request, classify_version(version));
        }
        classify_version(raw)
    }
}

fn valid_pnpm_name(name: &str) -> bool {
    let valid_part = |part: &str| {
        !part.is_empty()
            && !part.starts_with('.')
            && part
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-' | b'~'))
    };
    if let Some(scoped) = name.strip_prefix('@') {
        scoped
            .split_once('/')
            .is_some_and(|(scope, name)| valid_part(scope) && valid_part(name))
    } else {
        valid_part(name)
    }
}

// The shared Version parser also accepts Python syntax. A legacy registry
// locator must have a three-component release and no path or protocol syntax.
fn legacy_pnpm_version(raw: &str) -> Option<Version> {
    let release = raw.split(['-', '+']).next()?;
    if release.split('.').count() != 3
        || !release.bytes().all(|c| c.is_ascii_digit() || c == b'.')
        || !raw
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'+'))
    {
        return None;
    }
    Version::from_str(raw).ok()
}

fn strip_legacy_peer_suffix(raw: &str) -> &str {
    match raw.split_once('_') {
        Some((version, suffix)) if !suffix.is_empty() && legacy_pnpm_version(version).is_some() => {
            version
        }
        _ => raw,
    }
}

fn pnpm_alias(name: &str, request: &Request<'_>, version: Resolution) -> Resolution {
    if name == request.upstream {
        version
    } else {
        other_source(format!("alias of {name}"))
    }
}

// ---------------------------------------------------------------------------
// npm
// ---------------------------------------------------------------------------

/// `package-lock.json` / `npm-shrinkwrap.json`.
///
/// v2/v3 (`packages`) record each importer (`""` for the root, the member's
/// path otherwise) with its declared edges, and every install location. The
/// edge resolves by Node's algorithm: `<importer>/node_modules/<L>`, then the
/// same under each ancestor directory, up to `node_modules/<L>`.
///
/// v1 (`dependencies` only) records the root project and nothing else, so
/// members have no importer.
pub struct NpmLock(NpmRecords);

enum NpmRecords {
    Packages(HashMap<String, NpmPackage>),
    Legacy(HashMap<String, NpmLegacyPackage>),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NpmDocument {
    lockfile_version: u64,
    packages: Option<HashMap<String, NpmPackage>>,
    #[serde(default)]
    dependencies: HashMap<String, NpmLegacyPackage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NpmPackage {
    #[serde(flatten)]
    edges: DeclaredEdges,
    name: Option<String>,
    version: Option<String>,
    resolved: Option<String>,
    #[serde(default)]
    link: bool,
    #[serde(default)]
    in_bundle: bool,
}

#[derive(Deserialize)]
struct NpmLegacyPackage {
    version: Option<String>,
    resolved: Option<String>,
    #[serde(default)]
    bundled: bool,
    #[serde(flatten)]
    _children: NpmLegacyChildren,
}

#[derive(Deserialize)]
struct NpmLegacyChildren {
    #[serde(default, rename = "dependencies")]
    _dependencies: HashMap<String, NpmLegacyPackage>,
}

impl NpmLock {
    fn parse(content: &str) -> Result<Self> {
        anyhow::ensure!(
            content.trim_start().starts_with('{'),
            "expected an npm lock object"
        );
        let parsed: NpmDocument = serde_json::from_str(content)?;
        let records = match parsed.lockfile_version {
            1 => {
                anyhow::ensure!(
                    parsed.packages.is_none(),
                    "npm lockfileVersion 1 has no packages map"
                );
                NpmRecords::Legacy(parsed.dependencies)
            }
            2 | 3 => NpmRecords::Packages(
                parsed
                    .packages
                    .context("npm lock is missing its packages map")?,
            ),
            // v4 introduced patched packages, which this reader cannot certify.
            version => anyhow::bail!("unsupported npm lockfileVersion {version}"),
        };
        Ok(Self(records))
    }

    fn lookup(&self, request: &Request<'_>) -> Resolution {
        match &self.0 {
            NpmRecords::Packages(packages) => Self::lookup_packages(packages, request),
            NpmRecords::Legacy(deps) => Self::lookup_legacy(deps, request),
        }
    }

    fn lookup_packages(
        packages: &HashMap<String, NpmPackage>,
        request: &Request<'_>,
    ) -> Resolution {
        let importer = if request.importer == "." {
            ""
        } else {
            request.importer
        };
        let Some(record) = packages.get(importer) else {
            return consumer_missing();
        };
        record.edges.check(request)?;

        // Node resolution: the importer's own node_modules, then each ancestor.
        let mut dir = importer;
        loop {
            let key = if dir.is_empty() {
                format!("node_modules/{}", request.local_key)
            } else {
                format!("{dir}/node_modules/{}", request.local_key)
            };
            if let Some(entry) = packages.get(&key) {
                return Self::classify_entry(entry, request);
            }
            if dir.is_empty() {
                return edge_missing();
            }
            dir = dir.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
    }

    fn classify_entry(entry: &NpmPackage, request: &Request<'_>) -> Resolution {
        if entry.link {
            let target = entry.resolved.as_deref().unwrap_or("?");
            return other_source(format!("link to {target}"));
        }
        // A bundled copy ships inside its parent's tarball; its version is
        // informational and says nothing about a registry release.
        if entry.in_bundle {
            return Err(UnknownReason::OtherSource(
                "the installed copy is bundled inside another package".to_string(),
            ));
        }
        if let Some(resolved) = entry.resolved.as_deref() {
            check_registry_tarball(resolved, request.upstream)?;
        }
        // An aliased install records the real package under `name`.
        if let Some(name) = entry.name.as_deref()
            && name != request.upstream
        {
            return other_source(format!("alias of {name}"));
        }
        match entry.version.as_deref() {
            Some(version) => classify_version(version),
            None => unreadable_version("<no version>".to_string()),
        }
    }

    fn lookup_legacy(
        deps: &HashMap<String, NpmLegacyPackage>,
        request: &Request<'_>,
    ) -> Resolution {
        if request.importer != "." {
            return consumer_missing();
        }
        let Some(entry) = deps.get(request.local_key) else {
            return edge_missing();
        };
        let Some(version) = entry.version.as_deref() else {
            return unreadable_version("<no version>".to_string());
        };
        // Source checks first: they apply to aliased entries too.
        if entry.bundled {
            return Err(UnknownReason::OtherSource(
                "the installed copy is bundled inside another package".to_string(),
            ));
        }
        if let Some(resolved) = entry.resolved.as_deref() {
            check_registry_tarball(resolved, request.upstream)?;
        }
        // v1 writes an alias as `npm:<upstream>@<version>`.
        if let Some(alias) = version.strip_prefix("npm:") {
            return match split_name(alias) {
                Some((name, v)) if name == request.upstream => classify_version(v),
                Some((name, _)) => other_source(format!("alias of {name}")),
                None => unreadable_version(version.to_string()),
            };
        }
        // A bare version is the package installed under the local key. When
        // the manifest now names a different upstream through an alias, that
        // copy is not evidence about the upstream.
        if request.local_key != request.upstream {
            return other_source(format!(
                "{} is not an alias of {}",
                request.local_key, request.upstream
            ));
        }
        classify_version(version)
    }
}

/// Recognize the tarball path used by the public npm and Yarn registries.
fn check_registry_tarball(resolved: &str, upstream: &str) -> Result<(), UnknownReason> {
    if let Ok(url) = reqwest::Url::parse(resolved)
        && matches!(url.scheme(), "http" | "https")
    {
        let matches_name = url.path().contains(&format!("/{upstream}/-/"));
        if matches_name && crate::npm::is_public_registry_host(&url) {
            return Ok(());
        }
        if !crate::npm::is_public_registry_host(&url)
            && (matches_name || !url.path().contains("/-/"))
        {
            // A third-party host can be a public mirror or a different registry.
            // The tarball spelling by itself cannot prove which package owns it.
            return Err(UnknownReason::UnverifiedRegistry(
                "lock file tarball is outside the known public npm endpoints".to_string(),
            ));
        }
    }
    other_source("a tarball or reference whose package identity could not be established")
        .map(|_| ())
}

// ---------------------------------------------------------------------------
// bun
// ---------------------------------------------------------------------------

/// Text `bun.lock` (JSONC).
///
/// `workspaces[k]` is importer `k`'s manifest (`""` for the root), so it says
/// which edges exist. `packages` is keyed by install path: a member's
/// non-hoisted copy lives at `<member name>/<L>`, the hoisted one at `<L>`.
/// When the member's name is also taken by an unrelated root package, bun
/// prefixes the member's paths with `./` so they do not collide; that case is
/// recognized from `packages[<member name>]` not being the workspace itself.
pub struct BunLock {
    workspaces: HashMap<String, BunWorkspace>,
    packages: HashMap<String, BunPackage>,
    unsupported_config: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BunDocument {
    lockfile_version: u64,
    #[serde(default)]
    config_version: u64,
    workspaces: HashMap<String, BunWorkspace>,
    // Bun treats an omitted packages map as empty.
    #[serde(default)]
    packages: HashMap<String, BunPackage>,
}

#[derive(Deserialize)]
struct BunWorkspace {
    #[serde(flatten)]
    edges: DeclaredEdges,
    name: Option<String>,
}

struct BunPackage {
    descriptor: String,
}

impl<'de> Deserialize<'de> for BunPackage {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PackageVisitor;

        impl<'de> serde::de::Visitor<'de> for PackageVisitor {
            type Value = BunPackage;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a Bun package array beginning with a descriptor string")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let descriptor = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(0, &self))?;
                // The remaining fields are source-specific. The descriptor
                // alone establishes name and version for registry tuples;
                // project registry selectors supply the registry evidence.
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(BunPackage { descriptor })
            }
        }

        deserializer.deserialize_seq(PackageVisitor)
    }
}

impl BunLock {
    fn parse(content: &str) -> Result<Self> {
        let content = strip_jsonc(content);
        anyhow::ensure!(
            content.trim_start().starts_with('{'),
            "expected a Bun lock object"
        );
        let parsed: BunDocument = serde_json::from_str(&content)?;
        // v2 keeps v1's layout. v3 introduces scoped overrides, which this
        // reader does not model.
        anyhow::ensure!(
            parsed.lockfile_version <= 2,
            "unsupported Bun lockfileVersion {}",
            parsed.lockfile_version
        );
        // configVersion selects install defaults independently of the format.
        Ok(Self {
            workspaces: parsed.workspaces,
            packages: parsed.packages,
            unsupported_config: (parsed.config_version > 1).then_some(parsed.config_version),
        })
    }

    fn descriptor(&self, key: &str) -> Option<&str> {
        self.packages
            .get(key)
            .map(|package| package.descriptor.as_str())
    }

    fn lookup(&self, request: &Request<'_>) -> Resolution {
        let importer = if request.importer == "." {
            ""
        } else {
            request.importer
        };
        if let Some(version) = self.unsupported_config {
            return Err(UnknownReason::UnsupportedResolution(format!(
                "bun.lock configVersion {version} is newer than ncu understands"
            )));
        }
        let Some(workspace) = self.workspaces.get(importer) else {
            return consumer_missing();
        };
        workspace.edges.check(request)?;

        let local = request.local_key;
        let mut keys = Vec::new();
        if !importer.is_empty() {
            let Some(name) = workspace.name.as_deref() else {
                return Err(UnknownReason::UnclearOwnership(
                    "bun.lock records this workspace without a name".to_string(),
                ));
            };
            let is_workspace = self
                .descriptor(name)
                .is_some_and(|d| d.starts_with(&format!("{name}@workspace:")));
            if is_workspace {
                keys.push(format!("{name}/{local}"));
            } else {
                keys.push(format!("./{name}/{local}"));
            }
        }
        keys.push(local.to_string());

        for key in &keys {
            if let Some(descriptor) = self.descriptor(key) {
                return Self::classify_descriptor(descriptor, request);
            }
        }
        edge_missing()
    }

    fn classify_descriptor(descriptor: &str, request: &Request<'_>) -> Resolution {
        let Some((name, version)) = split_name(descriptor) else {
            return unreadable_version(descriptor.to_string());
        };
        if name != request.upstream {
            return other_source(format!("alias of {name}"));
        }
        let version = strip_peer_suffix(version);
        // Any protocol (`workspace:`, `github:`, a URL) is a source; bare
        // registry entries carry only the version.
        if version.contains(':') || version.contains('/') {
            return other_source(version.to_string());
        }
        classify_version(version)
    }
}

// ---------------------------------------------------------------------------
// yarn
// ---------------------------------------------------------------------------

/// `yarn.lock`, classic (v1) or berry (`__metadata`).
///
/// Neither records which importer asked for which entry; both record the
/// descriptor (`<name>@<range>`) each entry resolves. A declaration resolves
/// through exactly one descriptor, so that is the one looked up - trying
/// several spellings could land on an entry that belongs to some other edge.
///
/// Features that rewrite descriptors before lookup (`resolutions`, a non-npm
/// `defaultProtocol`) make every lookup unknown rather than approximate.
pub struct YarnLock {
    berry: bool,
    /// descriptor -> entry
    entries: HashMap<String, YarnEntry>,
    /// Berry workspace paths recorded as `<name>@workspace:<path>`.
    workspaces: Vec<String>,
}

#[derive(Debug, Clone, Default)]
struct YarnEntry {
    version: Option<String>,
    /// Berry `resolution:` locator, e.g. `foo@npm:1.2.3`.
    resolution: Option<String>,
    /// Classic `resolved` URL.
    resolved: Option<String>,
}

impl YarnLock {
    fn parse(content: &str, context: &LockContext) -> Result<Self, UnknownReason> {
        if context.yarn_resolutions {
            return Err(UnknownReason::Redirected(
                "the root package.json declares yarn `resolutions`, which ncu does not model"
                    .to_string(),
            ));
        }
        if let Some(error) = &context.yarn_config_error {
            return Err(UnknownReason::UnclearOwnership(error.clone()));
        }
        if let Some(protocol) = &context.yarn_default_protocol {
            return Err(UnknownReason::Redirected(format!(
                ".yarnrc.yml sets defaultProtocol {protocol:?}, which ncu does not model"
            )));
        }

        let berry = content.lines().any(|l| l.starts_with("__metadata:"));
        let mut entries: HashMap<String, YarnEntry> = HashMap::new();
        let mut current: Vec<String> = Vec::new();
        let mut entry = YarnEntry::default();

        let mut flush = |current: &mut Vec<String>, entry: &mut YarnEntry| {
            for descriptor in current.drain(..) {
                entries.insert(descriptor, entry.clone());
            }
            *entry = YarnEntry::default();
        };

        for line in content.lines() {
            if line.trim().is_empty() || line.trim_start().starts_with('#') {
                continue;
            }
            let indented = line.starts_with(' ') || line.starts_with('\t');
            if !indented {
                flush(&mut current, &mut entry);
                let header = line.trim_end().trim_end_matches(':');
                if header == "__metadata" {
                    continue;
                }
                current = header
                    .split(", ")
                    .map(|d| d.trim().trim_matches('"').to_string())
                    .collect();
                continue;
            }
            // Only the entry's own two-space fields; nested maps are deeper.
            let depth = line.len() - line.trim_start().len();
            if depth != 2 {
                continue;
            }
            let field = line.trim();
            let (key, value) = match field.split_once(':') {
                Some((k, v)) if berry => (k.trim(), v.trim()),
                _ => match field.split_once(' ') {
                    Some((k, v)) => (k.trim(), v.trim()),
                    None => continue,
                },
            };
            let value = value.trim_matches('"').to_string();
            match key {
                "version" => entry.version = Some(value),
                "resolution" => entry.resolution = Some(value),
                "resolved" => entry.resolved = Some(value),
                _ => {}
            }
        }
        flush(&mut current, &mut entry);

        if berry && !entries.is_empty() && !entries.keys().any(|d| d.contains("@npm:")) {
            return Err(UnknownReason::UnsupportedResolution(
                "yarn.lock predates npm: descriptors, which ncu does not normalize".to_string(),
            ));
        }

        let workspaces = entries
            .keys()
            .filter_map(|d| split_name(d))
            .filter_map(|(_, range)| range.strip_prefix("workspace:"))
            .map(str::to_string)
            .collect();

        Ok(Self {
            berry,
            entries,
            workspaces,
        })
    }

    fn lookup(&self, request: &Request<'_>) -> Resolution {
        if self.berry && !self.workspaces.iter().any(|w| w == request.importer) {
            return consumer_missing();
        }

        let raw = request.raw_spec.trim();
        let has_protocol = raw
            .split_once(':')
            .is_some_and(|(p, _)| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric()));
        let descriptor = if self.berry && !has_protocol {
            format!("{}@npm:{raw}", request.local_key)
        } else {
            format!("{}@{raw}", request.local_key)
        };

        let Some(entry) = self.entries.get(&descriptor) else {
            return edge_missing();
        };

        if self.berry {
            let Some(resolution) = &entry.resolution else {
                return unreadable_version(format!("{descriptor} has no resolution"));
            };
            return match split_name(resolution) {
                Some((name, rest)) if name == request.upstream => match rest.strip_prefix("npm:") {
                    Some(version) => classify_version(version),
                    None => other_source(resolution.clone()),
                },
                Some((name, _)) => other_source(format!("alias of {name}")),
                None => unreadable_version(resolution.clone()),
            };
        }

        if let Some(resolved) = &entry.resolved {
            check_registry_tarball(resolved, request.upstream)?;
        }
        // A classic alias (`old@npm:foo@^1`) is only trustworthy when the
        // resolved tarball is the upstream package's own.
        if raw.starts_with("npm:")
            && !entry
                .resolved
                .as_deref()
                .is_some_and(|r| r.contains(&format!("/{}/-/", request.upstream)))
        {
            return Err(UnknownReason::UnclearOwnership(
                "yarn classic alias whose target ncu could not confirm".to_string(),
            ));
        }
        match &entry.version {
            Some(version) => classify_version(version),
            None => unreadable_version(format!("{descriptor} has no version")),
        }
    }
}

// ---------------------------------------------------------------------------
// JSONC
// ---------------------------------------------------------------------------

/// Strip JSONC comments and trailing commas so `serde_json` can read the text.
///
/// Only the two extensions bun actually emits are handled: `//` and `/* */`
/// comments, and a trailing comma before `}` or `]`. String literals and their
/// escapes are respected, so a `//` inside a URL, a `/*` inside a hash, or a
/// `,` at the end of a string all survive.
///
/// Two passes on purpose: comments are removed first, then trailing commas are
/// found on comment-free text. A single pass would have to look ahead through
/// a comment sitting between a comma and its closing bracket, and getting that
/// wrong turns a legal lock file into a parse error.
fn strip_jsonc(input: &str) -> String {
    strip_trailing_commas(&strip_comments(input))
}

/// Remove `//` and `/* */` comments outside string literals. Line comments
/// keep their newline so serde_json's error positions still point at the
/// right line of the original file.
fn strip_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;

    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }

        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            '/' if chars.peek() == Some(&'/') => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut prev = '\0';
                for c in chars.by_ref() {
                    if prev == '*' && c == '/' {
                        break;
                    }
                    prev = c;
                }
                out.push(' ');
            }
            _ => out.push(c),
        }
    }

    out
}

/// Remove a `,` that is followed, after optional whitespace, by `}` or `]`.
/// Runs on comment-free text; string literals are skipped verbatim.
fn strip_trailing_commas(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;

    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }

        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            ',' => {
                let next = chars.clone().find(|c| !c.is_whitespace());
                if !matches!(next, Some('}') | Some(']')) {
                    out.push(c);
                }
            }
            _ => out.push(c),
        }
    }

    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    fn load(suffix: &str, kind: LockfileType, body: &str) -> LockIndex {
        load_with(suffix, kind, body, &LockContext::default())
    }

    fn load_with(suffix: &str, kind: LockfileType, body: &str, ctx: &LockContext) -> LockIndex {
        let mut file = NamedTempFile::with_suffix(suffix).unwrap();
        write!(file, "{body}").unwrap();
        LockIndex::load(file.path(), kind, ctx).unwrap()
    }

    fn req<'a>(importer: &'a str, key: &'a str, raw_spec: &'a str) -> Request<'a> {
        Request {
            importer,
            local_key: key,
            upstream: key,
            raw_spec,
            section: "dependencies",
        }
    }

    // A lock entry written for an older range belongs to that range.
    #[test]
    fn a_changed_declaration_does_not_inherit_the_old_resolution() {
        let pnpm = load(".yaml", LockfileType::Pnpm, PNPM_WORKSPACE);
        assert_eq!(
            pnpm.lookup(&req("packages/core", "marked", "^19.0.0")),
            stale()
        );
        let npm = load(".json", LockfileType::Npm, NPM_WORKSPACE);
        assert_eq!(npm.lookup(&req("packages/a", "lodash", "^5.0.0")), stale());
        // pnpm: an edge that became an alias is stale, not a version of foo.
        let mut alias = req("packages/core", "marked", "npm:foo@^18.0.13");
        alias.upstream = "foo";
        assert_eq!(pnpm.lookup(&alias), stale());
    }

    #[test]
    fn npm_bundled_and_foreign_tarballs_are_not_registry_releases() {
        let lock = load(
            ".json",
            LockfileType::Npm,
            r#"{ "lockfileVersion": 3, "packages": {
                "": { "dependencies": { "a": "^1", "b": "^9" } },
                "node_modules/a": { "version": "1.0.0", "inBundle": true },
                "node_modules/b": { "version": "9.0.0", "resolved": "https://example.org/other/-/other-9.0.0.tgz" } } }"#,
        );
        assert!(matches!(
            lock.lookup(&req(".", "a", "^1")),
            Err(UnknownReason::OtherSource(_))
        ));
        assert!(matches!(
            lock.lookup(&req(".", "b", "^9")),
            Err(UnknownReason::OtherSource(_))
        ));
    }

    // A peer range is not a yarn resolution request: `foo@^1 || ^2` belongs to
    // whatever transitive dependency asked for it, not to the root's peer.
    #[test]
    fn yarn_peer_declarations_are_unknown() {
        let lock = load(
            ".lock",
            LockfileType::Yarn,
            "\"foo@^1 || ^2\":\n  version \"2.5.0\"\n  resolved \"https://registry.yarnpkg.com/foo/-/foo-2.5.0.tgz\"\n",
        );
        let mut peer = req(".", "foo", "^1 || ^2");
        peer.section = "peerDependencies";
        assert!(lock.lookup(&peer).is_err());
    }

    fn resolved(v: &str) -> Resolution {
        Version::from_str(v).map_err(|e| UnknownReason::UnreadableEntry(e.to_string()))
    }

    // --- pnpm ---

    const PNPM_WORKSPACE: &str = r"lockfileVersion: '9.0'
importers:
  .:
    devDependencies:
      biome:
        specifier: ^2.6.7
        version: 2.6.7
  packages/core:
    dependencies:
      marked:
        specifier: ^18.0.13
        version: 18.2.0
      marked-footnote:
        specifier: ^1.4.0
        version: 1.4.0(marked@18.2.0)
      pdf:
        specifier: workspace:*
        version: link:../pdf
      lib:
        specifier: github:folknor/lib#abc
        version: https://codeload.github.com/folknor/lib/tar.gz/abc
      old:
        specifier: npm:foo@^1.0.0
        version: foo@1.2.0
packages:
  marked@18.2.0: {}
  marked@17.0.0: {}
";

    // The mdforge case: a member's edge resolves through its own importer, not
    // the root's, and not the highest copy anywhere in the file.
    #[test]
    fn pnpm_member_resolves_through_its_own_importer() {
        let lock = load(".yaml", LockfileType::Pnpm, PNPM_WORKSPACE);
        assert_eq!(
            lock.lookup(&req("packages/core", "marked", "^18.0.13")),
            resolved("18.2.0")
        );
        assert_eq!(
            lock.lookup(&req("packages/core", "marked-footnote", "^1.4.0")),
            resolved("1.4.0")
        );
        assert_eq!(lock.lookup(&req(".", "biome", "^2.6.7")), resolved("2.6.7"));
    }

    #[test]
    fn pnpm_never_borrows_from_another_importer() {
        let lock = load(".yaml", LockfileType::Pnpm, PNPM_WORKSPACE);
        assert_eq!(lock.lookup(&req(".", "marked", "^18.0.0")), edge_missing());
        assert_eq!(
            lock.lookup(&req("packages/new", "marked", "^18.0.0")),
            consumer_missing()
        );
    }

    #[test]
    fn pnpm_links_and_tarballs_are_sources_not_versions() {
        let lock = load(".yaml", LockfileType::Pnpm, PNPM_WORKSPACE);
        assert!(matches!(
            lock.lookup(&req("packages/core", "pdf", "workspace:*")),
            Err(UnknownReason::OtherSource(_))
        ));
        assert!(matches!(
            lock.lookup(&req("packages/core", "lib", "github:folknor/lib#abc")),
            Err(UnknownReason::OtherSource(_))
        ));
    }

    #[test]
    fn pnpm_alias_checks_the_upstream_identity() {
        let lock = load(".yaml", LockfileType::Pnpm, PNPM_WORKSPACE);
        let mut alias = req("packages/core", "old", "npm:foo@^1.0.0");
        alias.upstream = "foo";
        assert_eq!(lock.lookup(&alias), resolved("1.2.0"));
        alias.upstream = "bar";
        assert!(matches!(
            lock.lookup(&alias),
            Err(UnknownReason::OtherSource(_))
        ));
    }

    #[test]
    fn pnpm_pre_workspace_lockfile_is_the_root_importer() {
        let lock = load(
            ".yaml",
            LockfileType::Pnpm,
            "lockfileVersion: 5.4\nspecifiers:\n  lodash: ^4.0.0\n  bare: ^1\ndependencies:\n  lodash: 4.17.20\n",
        );
        assert_eq!(
            lock.lookup(&req(".", "lodash", "^4.0.0")),
            resolved("4.17.20")
        );
        // The separate specifiers map is the stale check for older files.
        assert_eq!(lock.lookup(&req(".", "lodash", "^5.0.0")), stale());
    }

    #[test]
    fn pnpm_edge_without_any_specifier_is_unknown() {
        let lock = load(
            ".yaml",
            LockfileType::Pnpm,
            "lockfileVersion: 5.4\ndependencies:\n  lodash: 4.17.20\n",
        );
        assert!(lock.lookup(&req(".", "lodash", "^4.0.0")).is_err());
    }

    #[test]
    fn pnpm_legacy_registry_aliases_and_peer_suffixes() {
        let v5 = load(
            ".yaml",
            LockfileType::Pnpm,
            r"lockfileVersion: 5.4
specifiers:
  old: npm:@scope/foo@^1
  bar: ^1
  path: ^1
dependencies:
  old: /@scope/foo/1.2.0_react@17.0.2
  bar: 1.4.0_react@17.0.2
  path: /opt/path/1.2.0
",
        );
        let v6 = load(
            ".yaml",
            LockfileType::Pnpm,
            r"lockfileVersion: '6.0'
dependencies:
  old:
    specifier: npm:@scope/foo@^1
    version: /@scope/foo@1.2.0(react@17.0.2)
",
        );
        let mut alias = req(".", "old", "npm:@scope/foo@^1");
        alias.upstream = "@scope/foo";
        assert_eq!(v5.lookup(&alias), resolved("1.2.0"));
        assert_eq!(v6.lookup(&alias), resolved("1.2.0"));
        assert_eq!(v5.lookup(&req(".", "bar", "^1")), resolved("1.4.0"));
        assert!(matches!(
            v5.lookup(&req(".", "path", "^1")),
            Err(UnknownReason::OtherSource(_))
        ));
        alias.upstream = "@scope/other";
        assert!(matches!(
            v6.lookup(&alias),
            Err(UnknownReason::OtherSource(_))
        ));
    }

    #[test]
    fn a_dev_install_cannot_supply_the_peer_declaration() {
        let pnpm = load(
            ".yaml",
            LockfileType::Pnpm,
            r"lockfileVersion: '9.0'
devDependencies:
  react:
    specifier: ^18.2.0
    version: 18.2.0
",
        );
        let npm = load(
            ".json",
            LockfileType::Npm,
            r#"{"lockfileVersion":3,"packages":{
                "":{"devDependencies":{"react":"^18.2.0"},"peerDependencies":{"react":">=17"}},
                "node_modules/react":{"version":"18.2.0"}
            }}"#,
        );
        let bun = load(
            ".lock",
            LockfileType::Bun,
            r#"{"lockfileVersion":1,"workspaces":{
                "":{"devDependencies":{"react":"^18.2.0"},"peerDependencies":{"react":">=17"}}
            },"packages":{"react":["react@18.2.0","",{},"sha512-test"]}}"#,
        );
        let mut peer = req(".", "react", ">=17");
        peer.section = "peerDependencies";
        let mut dev = req(".", "react", "^18.2.0");
        dev.section = "devDependencies";
        for lock in [pnpm, npm, bun] {
            assert!(matches!(
                lock.lookup(&peer),
                Err(UnknownReason::UnsupportedResolution(_))
            ));
            assert_eq!(lock.lookup(&dev), resolved("18.2.0"));
        }
    }

    // --- npm ---

    const NPM_WORKSPACE: &str = r#"{
  "lockfileVersion": 3,
  "packages": {
    "": { "workspaces": ["packages/*"], "dependencies": { "lodash": "^3.10.0" } },
    "packages/a": { "dependencies": { "lodash": "^4.0.0", "local": "^1.0.0", "old": "npm:foo@^1" } },
    "packages/group/b": { "dependencies": { "lodash": "^4.0.0", "gitdep": "^1.0.0" } },
    "node_modules/lodash": { "version": "3.10.1", "resolved": "https://registry.npmjs.org/lodash/-/lodash-3.10.1.tgz" },
    "packages/a/node_modules/lodash": { "version": "4.17.21", "resolved": "https://registry.npmjs.org/lodash/-/lodash-4.17.21.tgz" },
    "packages/node_modules/lodash": { "version": "4.17.10", "resolved": "https://registry.npmjs.org/lodash/-/lodash-4.17.10.tgz" },
    "node_modules/local": { "link": true, "resolved": "packages/local" },
    "packages/local": { "version": "99.0.0" },
    "node_modules/old": { "name": "foo", "version": "1.4.0", "resolved": "https://registry.npmjs.org/foo/-/foo-1.4.0.tgz" },
    "node_modules/gitdep": { "version": "1.2.0", "resolved": "git+ssh://git@github.com/u/gitdep.git#abc" }
  }
}"#;

    #[test]
    fn npm_member_local_copy_beats_the_hoisted_one() {
        let lock = load(".json", LockfileType::Npm, NPM_WORKSPACE);
        assert_eq!(
            lock.lookup(&req("packages/a", "lodash", "^4.0.0")),
            resolved("4.17.21")
        );
        assert_eq!(
            lock.lookup(&req(".", "lodash", "^3.10.0")),
            resolved("3.10.1")
        );
    }

    // Node walks every ancestor, so an intermediate node_modules wins over the
    // root one.
    #[test]
    fn npm_walks_every_ancestor_directory() {
        let lock = load(".json", LockfileType::Npm, NPM_WORKSPACE);
        assert_eq!(
            lock.lookup(&req("packages/group/b", "lodash", "^4.0.0")),
            resolved("4.17.10")
        );
    }

    #[test]
    fn npm_link_git_and_alias_are_checked_not_trusted() {
        let lock = load(".json", LockfileType::Npm, NPM_WORKSPACE);
        assert!(matches!(
            lock.lookup(&req("packages/a", "local", "^1.0.0")),
            Err(UnknownReason::OtherSource(_))
        ));
        assert!(matches!(
            lock.lookup(&req("packages/group/b", "gitdep", "^1.0.0")),
            Err(UnknownReason::OtherSource(_))
        ));
        let mut alias = req("packages/a", "old", "npm:foo@^1");
        alias.upstream = "foo";
        assert_eq!(lock.lookup(&alias), resolved("1.4.0"));
        alias.upstream = "bar";
        assert!(matches!(
            lock.lookup(&alias),
            Err(UnknownReason::OtherSource(_))
        ));
    }

    #[test]
    fn npm_requires_the_importer_and_the_edge() {
        let lock = load(".json", LockfileType::Npm, NPM_WORKSPACE);
        assert_eq!(
            lock.lookup(&req("packages/new", "lodash", "^4.0.0")),
            consumer_missing()
        );
        // Reachable through the hoisted copy, but packages/group/b never
        // declared it.
        assert_eq!(
            lock.lookup(&req("packages/group/b", "local", "^1.0.0")),
            edge_missing()
        );
    }

    #[test]
    fn npm_v1_answers_for_the_root_only() {
        let lock = load(
            ".json",
            LockfileType::Npm,
            r#"{ "lockfileVersion": 1, "dependencies": {
                "lodash": { "version": "4.17.20" },
                "old": { "version": "npm:foo@1.0.0" } } }"#,
        );
        assert_eq!(
            lock.lookup(&req(".", "lodash", "^4.0.0")),
            resolved("4.17.20")
        );
        assert_eq!(
            lock.lookup(&req("packages/a", "lodash", "^4.0.0")),
            consumer_missing()
        );
        let mut alias = req(".", "old", "npm:foo@^1");
        alias.upstream = "foo";
        assert_eq!(lock.lookup(&alias), resolved("1.0.0"));

        let bundled = load(
            ".json",
            LockfileType::Npm,
            r#"{ "lockfileVersion": 1, "dependencies": {
                "old": { "version": "npm:foo@1.0.0", "bundled": true },
                "far": { "version": "npm:foo@1.0.0", "resolved": "https://example.org/x/-/x-1.0.0.tgz" } } }"#,
        );
        assert!(matches!(
            bundled.lookup(&alias),
            Err(UnknownReason::OtherSource(_))
        ));
        let mut far = req(".", "far", "npm:foo@^1");
        far.upstream = "foo";
        assert!(matches!(
            bundled.lookup(&far),
            Err(UnknownReason::OtherSource(_))
        ));

        // `lodash` was a plain install; a manifest that now aliases it to foo
        // must not be told foo is at lodash's version.
        let mut renamed = req(".", "lodash", "npm:foo@^1");
        renamed.upstream = "foo";
        assert!(matches!(
            lock.lookup(&renamed),
            Err(UnknownReason::OtherSource(_))
        ));
    }

    #[test]
    fn npm_unreadable_versions_are_reported_not_dropped() {
        let lock = load(
            ".json",
            LockfileType::Npm,
            r#"{ "lockfileVersion": 3, "packages": {
                "": { "dependencies": { "broken": "^1" } },
                "node_modules/broken": { "version": "not-a-version" } } }"#,
        );
        assert_eq!(
            lock.lookup(&req(".", "broken", "^1")),
            unreadable_version("not-a-version".to_string())
        );
    }

    // --- bun ---

    #[test]
    fn bun_member_and_root_resolution() {
        let lock = load(
            ".lock",
            LockfileType::Bun,
            r#"{
  // bun lockfile
  "lockfileVersion": 1,
  "workspaces": {
    "": { "name": "root", "dependencies": { "lodash": "^4.17.0" }, },
    "packages/a": { "name": "a", "dependencies": { "lodash": "^3.0.0", "b": "workspace:*" } },
  },
  "packages": {
    "a": ["a@workspace:packages/a"],
    "b": ["b@workspace:packages/b"],
    "lodash": ["lodash@4.17.21", "", {}, "sha512-abc"],
    "a/lodash": ["lodash@3.10.1", "", {}, "sha512-def"],
  },
}"#,
        );
        assert_eq!(
            lock.lookup(&req(".", "lodash", "^4.17.0")),
            resolved("4.17.21")
        );
        assert_eq!(
            lock.lookup(&req("packages/a", "lodash", "^3.0.0")),
            resolved("3.10.1")
        );
        assert!(matches!(
            lock.lookup(&req("packages/a", "b", "workspace:*")),
            Err(UnknownReason::OtherSource(_))
        ));
        assert_eq!(
            lock.lookup(&req("packages/z", "lodash", "^3.0.0")),
            consumer_missing()
        );
    }

    // A workspace named like an unrelated root package: its paths are `./`
    // prefixed, and `foo/bar` belongs to the registry `foo`, not to it.
    #[test]
    fn bun_name_collision_uses_dot_prefixed_paths() {
        let lock = load(
            ".lock",
            LockfileType::Bun,
            r#"{
  "lockfileVersion": 1,
  "workspaces": {
    "": { "dependencies": { "foo": "^1.0.0" } },
    "packages/foo": { "name": "foo", "dependencies": { "bar": "^1.0.0" } }
  },
  "packages": {
    "foo": ["foo@1.0.0", "", {}, "x"],
    "foo/bar": ["bar@2.0.0", "", {}, "x"],
    "./foo/bar": ["bar@1.5.0", "", {}, "x"],
    "bar": ["bar@1.0.0", "", {}, "x"]
  }
}"#,
        );
        // The member's own `./foo/bar`, not registry foo's `foo/bar`.
        assert_eq!(
            lock.lookup(&req("packages/foo", "bar", "^1.0.0")),
            resolved("1.5.0")
        );
    }

    #[test]
    fn bun_collision_without_a_local_copy_falls_back_to_the_hoisted_one() {
        let lock = load(
            ".lock",
            LockfileType::Bun,
            r#"{
  "lockfileVersion": 1,
  "configVersion": 1,
  "workspaces": {
    "": { "dependencies": { "foo": "^1.0.0" } },
    "packages/foo": { "name": "foo", "dependencies": { "bar": "^1.0.0" } }
  },
  "packages": {
    "foo": ["foo@1.0.0", "", {}, "x"],
    "foo/bar": ["bar@2.0.0", "", {}, "x"],
    "bar": ["bar@1.0.0", "", {}, "x"]
  }
}"#,
        );
        assert_eq!(
            lock.lookup(&req("packages/foo", "bar", "^1.0.0")),
            resolved("1.0.0")
        );
    }

    #[test]
    fn bun_unknown_config_version_is_unknown() {
        let lock = load(
            ".lock",
            LockfileType::Bun,
            r#"{ "lockfileVersion": 1, "configVersion": 7, "workspaces": { "": { "dependencies": { "a": "^1" } } },
                 "packages": { "a": ["a@1.0.0", "", {}, "x"] } }"#,
        );
        assert!(lock.lookup(&req(".", "a", "^1")).is_err());
    }

    #[test]
    fn binary_bun_lockfile_is_unknown_for_everything() {
        let lock = load(".lockb", LockfileType::Bun, "");
        assert!(matches!(
            lock.lookup(&req(".", "x", "^1")),
            Err(UnknownReason::UnreadableLock(_))
        ));
    }

    #[test]
    fn malformed_or_unsupported_json_locks_fail_to_load() {
        for body in [
            "[]",
            "{}",
            r#"{"lockfileVersion":2,"dependencies":{}}"#,
            r#"{"lockfileVersion":3,"packages":[]}"#,
            r#"{"lockfileVersion":3,"packages":{"":{"dependencies":{"a":4}}}}"#,
            r#"{"lockfileVersion":3,"packages":{"node_modules/a":{"link":"true"}}}"#,
            r#"{"lockfileVersion":1,"dependencies":{"a":[]}}"#,
            r#"{"lockfileVersion":99,"packages":{}}"#,
        ] {
            assert_lock_load_error(".json", LockfileType::Npm, body);
        }
        for body in [
            "[]",
            "{}",
            r#"{"lockfileVersion":1,"workspaces":{"":[]}}"#,
            r#"{"lockfileVersion":1,"workspaces":{},"packages":[]}"#,
            r#"{"lockfileVersion":1,"workspaces":{},"packages":{"a":[]}}"#,
            r#"{"lockfileVersion":1,"workspaces":{},"packages":{"a":[4]}}"#,
            r#"{"lockfileVersion":1,"configVersion":"1","workspaces":{}}"#,
            r#"{"lockfileVersion":99,"workspaces":{}}"#,
        ] {
            assert_lock_load_error(".lock", LockfileType::Bun, body);
        }
    }

    fn assert_lock_load_error(suffix: &str, kind: LockfileType, body: &str) {
        let mut file = NamedTempFile::with_suffix(suffix).unwrap();
        write!(file, "{body}").unwrap();
        assert!(
            LockIndex::load(file.path(), kind, &LockContext::default()).is_err(),
            "accepted {body}"
        );
    }

    #[test]
    fn valid_empty_json_locks_still_report_missing_edges() {
        let npm = load(".json", LockfileType::Npm, r#"{"lockfileVersion":1}"#);
        let bun = load(
            ".lock",
            LockfileType::Bun,
            r#"{"lockfileVersion":2,"workspaces":{"":{}}}"#,
        );
        for lock in [npm, bun] {
            assert_eq!(lock.lookup(&req(".", "a", "^1")), edge_missing());
        }
    }

    // --- yarn ---

    #[test]
    fn yarn_classic_resolves_the_declarations_own_descriptor() {
        let lock = load(
            ".lock",
            LockfileType::Yarn,
            "# yarn lockfile v1\n\n\
foo@^1.0.0:\n  version \"1.2.0\"\n  resolved \"https://registry.yarnpkg.com/foo/-/foo-1.2.0.tgz\"\n\n\
foo@~1.9.0:\n  version \"1.9.5\"\n  resolved \"https://registry.yarnpkg.com/foo/-/foo-1.9.5.tgz\"\n",
        );
        // "Highest candidate" would say 1.9.5; the declaration resolves 1.2.0.
        assert_eq!(lock.lookup(&req(".", "foo", "^1.0.0")), resolved("1.2.0"));
        assert_eq!(lock.lookup(&req(".", "foo", "^2.0.0")), edge_missing());
    }

    #[test]
    fn yarn_berry_uses_one_npm_descriptor_and_checks_the_locator() {
        let lock = load(
            ".lock",
            LockfileType::Yarn,
            "__metadata:\n  version: 8\n\n\
\"app@workspace:.\":\n  version: 0.0.0-use.local\n  resolution: \"app@workspace:.\"\n\n\
\"a@workspace:packages/a\":\n  version: 0.0.0-use.local\n  resolution: \"a@workspace:packages/a\"\n\n\
\"foo@npm:^1.0.0\":\n  version: 1.4.0\n  resolution: \"foo@npm:1.4.0\"\n  dependencies:\n    bar: \"npm:^2\"\n\n\
\"g@npm:^1.0.0\":\n  version: 1.0.0\n  resolution: \"g@https://example.com/g.tgz\"\n",
        );
        assert_eq!(
            lock.lookup(&req("packages/a", "foo", "^1.0.0")),
            resolved("1.4.0")
        );
        assert!(matches!(
            lock.lookup(&req(".", "g", "^1.0.0")),
            Err(UnknownReason::OtherSource(_))
        ));
        assert_eq!(
            lock.lookup(&req("packages/z", "foo", "^1.0.0")),
            consumer_missing()
        );
    }

    #[test]
    fn yarn_resolutions_and_default_protocol_make_everything_unknown() {
        let body = "foo@^1.0.0:\n  version \"1.2.0\"\n";
        let ctx = LockContext {
            yarn_resolutions: true,
            ..Default::default()
        };
        let lock = load_with(".lock", LockfileType::Yarn, body, &ctx);
        assert!(matches!(
            lock.lookup(&req(".", "foo", "^1.0.0")),
            Err(UnknownReason::Redirected(_))
        ));

        let ctx = LockContext {
            yarn_default_protocol: Some("patch:".to_string()),
            ..Default::default()
        };
        let lock = load_with(".lock", LockfileType::Yarn, body, &ctx);
        assert!(matches!(
            lock.lookup(&req(".", "foo", "^1.0.0")),
            Err(UnknownReason::Redirected(_))
        ));
    }

    // --- JSONC ---

    #[test]
    fn strip_jsonc_leaves_string_contents_alone() {
        let input = r#"{
  // leading
  "url": "https://x/y",
  /* c */ "a": [1, 2,],
}"#;
        let parsed: serde_json::Value = serde_json::from_str(&strip_jsonc(input)).unwrap();
        assert_eq!(parsed["url"], "https://x/y");
        assert_eq!(parsed["a"][1], 2);
    }

    #[test]
    fn strip_jsonc_survives_adversarial_strings_and_comment_placement() {
        // `/*` and `//` inside strings, an escaped quote, a comma that is the
        // last character of a string, and a comment sitting between a trailing
        // comma and its closing bracket.
        let input = r#"{
  "hash": "sha512-ab/*cd*/ef//gh",
  "quoted": "say \"hi\", // not a comment",
  "trailing": "ends with a comma,",
  "list": [1, 2, // last
  ],
  "obj": { "k": "v", /* done */ },
}"#;
        let parsed: serde_json::Value = serde_json::from_str(&strip_jsonc(input)).unwrap();
        assert_eq!(parsed["hash"], "sha512-ab/*cd*/ef//gh");
        assert_eq!(parsed["quoted"], "say \"hi\", // not a comment");
        assert_eq!(parsed["trailing"], "ends with a comma,");
        assert_eq!(parsed["list"][1], 2);
        assert_eq!(parsed["obj"]["k"], "v");
    }
}
