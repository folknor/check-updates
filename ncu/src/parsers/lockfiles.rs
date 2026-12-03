//! Lock-file lookup: which version did *this* declaration resolve to?
//!
//! Every format answers one exact question - "importer `k` declares local key
//! `L`; what did the lock file resolve that edge to?" - and nothing else. There
//! is deliberately no pool of "versions seen somewhere in the lock file": a copy
//! installed for another workspace member, another range, or another package
//! entirely is not evidence about this one, and borrowing it is how a
//! dependency got reported as up to date when its own resolution was unknown.
//!
//! The rule, shared by all formats: a [`Resolution::Resolved`] is returned only
//! when the format proves both the dependency edge and the registry identity
//! of what it resolved to. Anything the format records that we do not model -
//! a link, a git or tarball source, an alias to a different package, a
//! resolution-rewriting feature - becomes a non-`Resolved` state with a
//! reason, never a guess. See `reference/resolution-principles.md`.

use anyhow::{Context, Result};
use check_updates_core::Version;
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
    Resolution::Unknown(
        "the lock file was written for a different range of this dependency; run an install"
            .to_string(),
    )
}

/// What the lock file says about one dependency edge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    /// The edge resolved to this registry version of `upstream`.
    Resolved(Version),
    /// The edge resolved to something that is not a registry release of
    /// `upstream`: a link, a local path, git, a tarball, or another package.
    Source(String),
    /// The lock file records the edge, but its version could not be parsed.
    Unreadable(String),
    /// The importer is in the lock file, but this edge is not.
    Absent,
    /// The lock file has no record of this importer at all.
    NoImporter,
    /// The lock file cannot answer for a reason that applies to it as a whole
    /// (an unreadable format, a resolution feature ncu does not model).
    Unknown(String),
}

impl Resolution {
    /// Human-readable reason for every non-`Resolved` state.
    pub fn reason(&self) -> Option<String> {
        match self {
            Resolution::Resolved(_) => None,
            Resolution::Source(source) => Some(format!(
                "lock file resolves it to a non-registry source ({source})"
            )),
            Resolution::Unreadable(raw) => {
                Some(format!("lock file version {raw:?} could not be read"))
            }
            Resolution::Absent => Some("not in the lock file; run an install".to_string()),
            Resolution::NoImporter => Some(
                "the lock file has no entry for this package's directory; run an install"
                    .to_string(),
            ),
            Resolution::Unknown(reason) => Some(reason.clone()),
        }
    }
}

/// A parsed lock file, ready for [`LockIndex::lookup`].
pub enum LockIndex {
    Pnpm(PnpmLock),
    Npm(NpmLock),
    Yarn(YarnLock),
    Bun(BunLock),
    /// A lock file that exists but answers nothing, with the reason.
    Opaque(String),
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
            return Ok(LockIndex::Opaque(format!(
                "{} is bun's binary lock file, which ncu cannot read; run `bun install --save-text-lockfile` to produce bun.lock",
                path.display()
            )));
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
        match self {
            LockIndex::Pnpm(lock) => lock.lookup(request),
            LockIndex::Npm(lock) => lock.lookup(request),
            LockIndex::Yarn(lock) => lock.lookup(request),
            LockIndex::Bun(lock) => lock.lookup(request),
            LockIndex::Opaque(reason) => Resolution::Unknown(reason.clone()),
        }
    }
}

/// Classify a version string that a lock file recorded for an edge, after any
/// format-specific prefix has been removed: a registry semver, or a source.
fn classify_version(raw: &str) -> Resolution {
    if is_source(raw) {
        return Resolution::Source(raw.to_string());
    }
    match Version::from_str(raw) {
        Ok(version) => Resolution::Resolved(version),
        Err(_) => Resolution::Unreadable(raw.to_string()),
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

/// Whether an importer record (npm `packages[k]`, bun `workspaces[k]`)
/// declares this edge, and under the specifier the manifest still has.
/// `None`: not declared at all. `Some(false)`: declared under another range.
fn recorded_edge(
    record: &serde_json::Value,
    fields: &[&str],
    request: &Request<'_>,
) -> Option<bool> {
    let mut declared = false;
    for field in fields {
        let Some(spec) = record
            .get(field)
            .and_then(|v| v.as_object())
            .and_then(|m| m.get(request.local_key))
        else {
            continue;
        };
        declared = true;
        if spec.as_str().map(str::trim) == Some(request.raw_spec.trim()) {
            return Some(true);
        }
    }
    declared.then_some(false)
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
/// which is read as importer `"."`.
pub struct PnpmLock {
    importers: HashMap<String, HashMap<String, PnpmEdge>>,
}

struct PnpmEdge {
    /// v9 records the declared specifier; older formats do not.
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
        Ok(Self { importers })
    }

    fn edges(importer: &serde_yaml::Value) -> HashMap<String, PnpmEdge> {
        let mut edges = HashMap::new();
        // Before v9 the declared specifiers live in a separate map beside the
        // edges rather than inline in each one.
        let specifiers = importer.get("specifiers").and_then(|v| v.as_mapping());
        for field in Self::FIELDS {
            let Some(map) = importer.get(field).and_then(|v| v.as_mapping()) else {
                continue;
            };
            for (name, entry) in map {
                let Some(name) = name.as_str() else { continue };
                // v9: { specifier, version }; v5/v6: a bare version string.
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
            return Resolution::NoImporter;
        };
        let Some(edge) = edges.get(request.local_key) else {
            return Resolution::Absent;
        };
        // Without the declared specifier there is no proof the edge belongs to
        // the current declaration rather than an older one.
        match edge.specifier.as_deref() {
            Some(s) if s == request.raw_spec.trim() => {}
            Some(_) => return stale(),
            None => {
                return Resolution::Unknown(
                    "the lock file does not record which range this edge was resolved for"
                        .to_string(),
                );
            }
        }
        let raw = strip_peer_suffix(&edge.version);
        if is_source(raw) {
            return Resolution::Source(raw.to_string());
        }
        // An aliased edge records `<upstream>@<version>`; the alias target must
        // be the package we are about to compare against.
        if let Some((name, version)) = split_name(raw) {
            if name != request.upstream {
                return Resolution::Source(format!("alias of {name}"));
            }
            return classify_version(version);
        }
        classify_version(raw)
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
pub enum NpmLock {
    Packages(serde_json::Map<String, serde_json::Value>),
    Legacy(serde_json::Map<String, serde_json::Value>),
}

impl NpmLock {
    const EDGE_FIELDS: [&'static str; 4] = [
        "dependencies",
        "devDependencies",
        "optionalDependencies",
        "peerDependencies",
    ];

    fn parse(content: &str) -> Result<Self> {
        let parsed: serde_json::Value = serde_json::from_str(content)?;
        if let Some(packages) = parsed.get("packages").and_then(|v| v.as_object()) {
            return Ok(NpmLock::Packages(packages.clone()));
        }
        let deps = parsed
            .get("dependencies")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        Ok(NpmLock::Legacy(deps))
    }

    fn lookup(&self, request: &Request<'_>) -> Resolution {
        match self {
            NpmLock::Packages(packages) => Self::lookup_packages(packages, request),
            NpmLock::Legacy(deps) => Self::lookup_legacy(deps, request),
        }
    }

    fn lookup_packages(
        packages: &serde_json::Map<String, serde_json::Value>,
        request: &Request<'_>,
    ) -> Resolution {
        let importer = if request.importer == "." {
            ""
        } else {
            request.importer
        };
        let Some(record) = packages.get(importer) else {
            return Resolution::NoImporter;
        };
        match recorded_edge(record, &Self::EDGE_FIELDS, request) {
            None => return Resolution::Absent,
            Some(false) => return stale(),
            Some(true) => {}
        }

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
                return Resolution::Absent;
            }
            dir = dir.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
    }

    fn classify_entry(entry: &serde_json::Value, request: &Request<'_>) -> Resolution {
        if entry.get("link").and_then(serde_json::Value::as_bool) == Some(true) {
            let target = entry
                .get("resolved")
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            return Resolution::Source(format!("link to {target}"));
        }
        // A bundled copy ships inside its parent's tarball; its version is
        // informational and says nothing about a registry release.
        if entry.get("inBundle").and_then(serde_json::Value::as_bool) == Some(true) {
            return Resolution::Unknown(
                "the installed copy is bundled inside another package".to_string(),
            );
        }
        if let Some(resolved) = entry.get("resolved").and_then(|v| v.as_str())
            && !is_registry_tarball(resolved, request.upstream)
        {
            return Resolution::Source(resolved.to_string());
        }
        // An aliased install records the real package under `name`.
        if let Some(name) = entry.get("name").and_then(|v| v.as_str())
            && name != request.upstream
        {
            return Resolution::Source(format!("alias of {name}"));
        }
        match entry.get("version").and_then(|v| v.as_str()) {
            Some(version) => classify_version(version),
            None => Resolution::Unreadable("<no version>".to_string()),
        }
    }

    fn lookup_legacy(
        deps: &serde_json::Map<String, serde_json::Value>,
        request: &Request<'_>,
    ) -> Resolution {
        if request.importer != "." {
            return Resolution::NoImporter;
        }
        let Some(entry) = deps.get(request.local_key) else {
            return Resolution::Absent;
        };
        let Some(version) = entry.get("version").and_then(|v| v.as_str()) else {
            return Resolution::Unreadable("<no version>".to_string());
        };
        // Source checks first: they apply to aliased entries too.
        if entry.get("bundled").and_then(serde_json::Value::as_bool) == Some(true) {
            return Resolution::Unknown(
                "the installed copy is bundled inside another package".to_string(),
            );
        }
        if let Some(resolved) = entry.get("resolved").and_then(|v| v.as_str())
            && !is_registry_tarball(resolved, request.upstream)
        {
            return Resolution::Source(resolved.to_string());
        }
        // v1 writes an alias as `npm:<upstream>@<version>`.
        if let Some(alias) = version.strip_prefix("npm:") {
            return match split_name(alias) {
                Some((name, v)) if name == request.upstream => classify_version(v),
                Some((name, _)) => Resolution::Source(format!("alias of {name}")),
                None => Resolution::Unreadable(version.to_string()),
            };
        }
        // A bare version is the package installed under the local key. When
        // the manifest now names a different upstream through an alias, that
        // copy is not evidence about the upstream.
        if request.local_key != request.upstream {
            return Resolution::Source(format!(
                "{} is not an alias of {}",
                request.local_key, request.upstream
            ));
        }
        classify_version(version)
    }
}

/// A registry tarball URL for `upstream` has the `/<upstream>/-/` shape every
/// npm registry (and mirror) uses. Git, `file:`, arbitrary tarball URLs and
/// another package's tarball do not.
fn is_registry_tarball(resolved: &str, upstream: &str) -> bool {
    (resolved.starts_with("https://") || resolved.starts_with("http://"))
        && resolved.contains(&format!("/{upstream}/-/"))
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
    workspaces: serde_json::Map<String, serde_json::Value>,
    packages: serde_json::Map<String, serde_json::Value>,
    /// Set for a `configVersion` this reader has not been checked against.
    unsupported: Option<String>,
}

impl BunLock {
    const EDGE_FIELDS: [&'static str; 4] = [
        "dependencies",
        "devDependencies",
        "optionalDependencies",
        "peerDependencies",
    ];

    fn parse(content: &str) -> Result<Self> {
        let parsed: serde_json::Value = serde_json::from_str(&strip_jsonc(content))?;
        let object = |key: &str| {
            parsed
                .get(key)
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default()
        };
        // `configVersion` 0 and 1 select install defaults (hoisted vs isolated
        // linker) but serialize the same key scheme. A later value is not one
        // this reader knows.
        let unsupported = parsed
            .get("configVersion")
            .and_then(serde_json::Value::as_u64)
            .filter(|v| *v > 1)
            .map(|v| format!("bun.lock configVersion {v} is newer than ncu understands"));
        Ok(Self {
            workspaces: object("workspaces"),
            packages: object("packages"),
            unsupported,
        })
    }

    fn descriptor(&self, key: &str) -> Option<&str> {
        self.packages
            .get(key)
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|v| v.as_str())
    }

    fn lookup(&self, request: &Request<'_>) -> Resolution {
        let importer = if request.importer == "." {
            ""
        } else {
            request.importer
        };
        if let Some(reason) = &self.unsupported {
            return Resolution::Unknown(reason.clone());
        }
        let Some(workspace) = self.workspaces.get(importer) else {
            return Resolution::NoImporter;
        };
        match recorded_edge(workspace, &Self::EDGE_FIELDS, request) {
            None => return Resolution::Absent,
            Some(false) => return stale(),
            Some(true) => {}
        }

        let local = request.local_key;
        let mut keys = Vec::new();
        if !importer.is_empty() {
            let Some(name) = workspace.get("name").and_then(|v| v.as_str()) else {
                return Resolution::Unknown(
                    "bun.lock records this workspace without a name".to_string(),
                );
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
        Resolution::Absent
    }

    fn classify_descriptor(descriptor: &str, request: &Request<'_>) -> Resolution {
        let Some((name, version)) = split_name(descriptor) else {
            return Resolution::Unreadable(descriptor.to_string());
        };
        if name != request.upstream {
            return Resolution::Source(format!("alias of {name}"));
        }
        let version = strip_peer_suffix(version);
        // Any protocol (`workspace:`, `github:`, a URL) is a source; bare
        // registry entries carry only the version.
        if version.contains(':') || version.contains('/') {
            return Resolution::Source(version.to_string());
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
    fn parse(content: &str, context: &LockContext) -> std::result::Result<Self, String> {
        if context.yarn_resolutions {
            return Err(
                "the root package.json declares yarn `resolutions`, which ncu does not model"
                    .to_string(),
            );
        }
        if let Some(error) = &context.yarn_config_error {
            return Err(error.clone());
        }
        if let Some(protocol) = &context.yarn_default_protocol {
            return Err(format!(
                ".yarnrc.yml sets defaultProtocol {protocol:?}, which ncu does not model"
            ));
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
            return Err(
                "yarn.lock predates npm: descriptors, which ncu does not normalize".to_string(),
            );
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
        // A peer range is a constraint on what the consumer provides, not a
        // request yarn resolves, so no descriptor entry belongs to it.
        if request.section == "peerDependencies" {
            return Resolution::Unknown(
                "yarn does not resolve peer declarations on their own".to_string(),
            );
        }
        if self.berry && !self.workspaces.iter().any(|w| w == request.importer) {
            return Resolution::NoImporter;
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
            return Resolution::Absent;
        };

        if self.berry {
            let Some(resolution) = &entry.resolution else {
                return Resolution::Unreadable(format!("{descriptor} has no resolution"));
            };
            return match split_name(resolution) {
                Some((name, rest)) if name == request.upstream => match rest.strip_prefix("npm:") {
                    Some(version) => classify_version(version),
                    None => Resolution::Source(resolution.clone()),
                },
                Some((name, _)) => Resolution::Source(format!("alias of {name}")),
                None => Resolution::Unreadable(resolution.clone()),
            };
        }

        if let Some(resolved) = &entry.resolved
            && !is_registry_tarball(resolved, request.upstream)
        {
            return Resolution::Source(resolved.clone());
        }
        // A classic alias (`old@npm:foo@^1`) is only trustworthy when the
        // resolved tarball is the upstream package's own.
        if raw.starts_with("npm:")
            && !entry
                .resolved
                .as_deref()
                .is_some_and(|r| r.contains(&format!("/{}/-/", request.upstream)))
        {
            return Resolution::Unknown(
                "yarn classic alias whose target ncu could not confirm".to_string(),
            );
        }
        match &entry.version {
            Some(version) => classify_version(version),
            None => Resolution::Unreadable(format!("{descriptor} has no version")),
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
            Resolution::Unknown(_)
        ));
        assert!(matches!(
            lock.lookup(&req(".", "b", "^9")),
            Resolution::Source(_)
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
        assert!(matches!(lock.lookup(&peer), Resolution::Unknown(_)));
    }

    fn resolved(v: &str) -> Resolution {
        Resolution::Resolved(Version::from_str(v).unwrap())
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
        assert_eq!(
            lock.lookup(&req(".", "marked", "^18.0.0")),
            Resolution::Absent
        );
        assert_eq!(
            lock.lookup(&req("packages/new", "marked", "^18.0.0")),
            Resolution::NoImporter
        );
    }

    #[test]
    fn pnpm_links_and_tarballs_are_sources_not_versions() {
        let lock = load(".yaml", LockfileType::Pnpm, PNPM_WORKSPACE);
        assert!(matches!(
            lock.lookup(&req("packages/core", "pdf", "workspace:*")),
            Resolution::Source(_)
        ));
        assert!(matches!(
            lock.lookup(&req("packages/core", "lib", "github:folknor/lib#abc")),
            Resolution::Source(_)
        ));
    }

    #[test]
    fn pnpm_alias_checks_the_upstream_identity() {
        let lock = load(".yaml", LockfileType::Pnpm, PNPM_WORKSPACE);
        let mut alias = req("packages/core", "old", "npm:foo@^1.0.0");
        alias.upstream = "foo";
        assert_eq!(lock.lookup(&alias), resolved("1.2.0"));
        alias.upstream = "bar";
        assert!(matches!(lock.lookup(&alias), Resolution::Source(_)));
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
        assert!(matches!(
            lock.lookup(&req(".", "lodash", "^4.0.0")),
            Resolution::Unknown(_)
        ));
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
            Resolution::Source(_)
        ));
        assert!(matches!(
            lock.lookup(&req("packages/group/b", "gitdep", "^1.0.0")),
            Resolution::Source(_)
        ));
        let mut alias = req("packages/a", "old", "npm:foo@^1");
        alias.upstream = "foo";
        assert_eq!(lock.lookup(&alias), resolved("1.4.0"));
        alias.upstream = "bar";
        assert!(matches!(lock.lookup(&alias), Resolution::Source(_)));
    }

    #[test]
    fn npm_requires_the_importer_and_the_edge() {
        let lock = load(".json", LockfileType::Npm, NPM_WORKSPACE);
        assert_eq!(
            lock.lookup(&req("packages/new", "lodash", "^4.0.0")),
            Resolution::NoImporter
        );
        // Reachable through the hoisted copy, but packages/group/b never
        // declared it.
        assert_eq!(
            lock.lookup(&req("packages/group/b", "local", "^1.0.0")),
            Resolution::Absent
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
            Resolution::NoImporter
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
        assert!(matches!(bundled.lookup(&alias), Resolution::Unknown(_)));
        let mut far = req(".", "far", "npm:foo@^1");
        far.upstream = "foo";
        assert!(matches!(bundled.lookup(&far), Resolution::Source(_)));

        // `lodash` was a plain install; a manifest that now aliases it to foo
        // must not be told foo is at lodash's version.
        let mut renamed = req(".", "lodash", "npm:foo@^1");
        renamed.upstream = "foo";
        assert!(matches!(lock.lookup(&renamed), Resolution::Source(_)));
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
            Resolution::Unreadable("not-a-version".to_string())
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
            Resolution::Source(_)
        ));
        assert_eq!(
            lock.lookup(&req("packages/z", "lodash", "^3.0.0")),
            Resolution::NoImporter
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
            r#"{ "configVersion": 7, "workspaces": { "": { "dependencies": { "a": "^1" } } },
                 "packages": { "a": ["a@1.0.0", "", {}, "x"] } }"#,
        );
        assert!(matches!(
            lock.lookup(&req(".", "a", "^1")),
            Resolution::Unknown(_)
        ));
    }

    #[test]
    fn binary_bun_lockfile_is_unknown_for_everything() {
        let lock = load(".lockb", LockfileType::Bun, "");
        assert!(matches!(
            lock.lookup(&req(".", "x", "^1")),
            Resolution::Unknown(_)
        ));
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
        assert_eq!(lock.lookup(&req(".", "foo", "^2.0.0")), Resolution::Absent);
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
            Resolution::Source(_)
        ));
        assert_eq!(
            lock.lookup(&req("packages/z", "foo", "^1.0.0")),
            Resolution::NoImporter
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
            Resolution::Unknown(_)
        ));

        let ctx = LockContext {
            yarn_default_protocol: Some("patch:".to_string()),
            ..Default::default()
        };
        let lock = load_with(".lock", LockfileType::Yarn, body, &ctx);
        assert!(matches!(
            lock.lookup(&req(".", "foo", "^1.0.0")),
            Resolution::Unknown(_)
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
