//! Alternative Cargo registries: finding a registry's index, and reading a
//! crate's releases from it.
//!
//! Registry aliases resolve to their index identity before lookup. crates.io
//! uses its release API. Alternate indexes must support the sparse protocol
//! to be queried.
//!
//! Anything that keeps the registry's identity or answer from being
//! established - an unresolvable name, unreadable configuration, a git index,
//! authentication, an unreadable index record - leaves the dependency not
//! checked or the lookup failed, with the reason. Nothing falls back to
//! crates.io. See `reference/resolution-principles.md`.
//!
//! Source replacement (`[source]`) is deliberately not consulted: Cargo
//! requires a replacement to be equivalent, ccu queries the original index,
//! and Cargo.lock records the original source identity.

use check_updates_core::fetch::{
    FetchClient, FetchError, FetchErrorKind, Registry, Release, Withdrawal, classify_status,
    classify_transport, package_info,
};
use check_updates_core::{PackageInfo, Version};
use reqwest::StatusCode;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::str::FromStr;

/// A Cargo source after resolving a manifest alias, or as recorded by Cargo.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CargoSource {
    CratesIo,
    Sparse(RegistryId),
    GitIndex,
    InvalidRegistry,
    Git,
    Path,
    Unknown,
}

impl CargoSource {
    pub fn from_record(source: Option<&str>) -> Self {
        let Some(source) = source else {
            return Self::Path;
        };
        if let Some(index) = source.strip_prefix("registry+") {
            return Self::from_index(index);
        }
        if source.starts_with("sparse+") {
            return Self::from_index(source);
        }
        if source.starts_with("git+") {
            return Self::Git;
        }
        if source.starts_with("path+") {
            return Self::Path;
        }
        Self::Unknown
    }

    fn from_index(index: &str) -> Self {
        if let Some(url) = index.strip_prefix("sparse+") {
            if canonical_url(url).as_deref() == Some("https://index.crates.io") {
                return Self::CratesIo;
            }
            return RegistryId::sparse(index).map_or(Self::InvalidRegistry, Self::Sparse);
        }
        if canonical_url(index).as_deref() == Some("https://github.com/rust-lang/crates.io-index") {
            return Self::CratesIo;
        }
        match reqwest::Url::parse(index) {
            Ok(url) if matches!(url.scheme(), "https" | "http" | "ssh" | "git" | "file") => {
                Self::GitIndex
            }
            _ => Self::InvalidRegistry,
        }
    }

    pub fn is_registry(&self) -> bool {
        matches!(
            self,
            Self::CratesIo | Self::Sparse(_) | Self::GitIndex | Self::InvalidRegistry
        )
    }
}

/// Why a registry lookup could not be attempted.
#[derive(Debug, Clone, PartialEq, Eq, Hash, thiserror::Error)]
pub enum RegistryUnavailable {
    #[error("registry {0} is not configured")]
    Unconfigured(String),
    #[error("registry {0} uses a git index, which ccu cannot read")]
    GitIndex(String),
    #[error(
        "registry {0} has an index URL ccu cannot use (unparsable, or carrying credentials, a query or a fragment)"
    )]
    InvalidUrl(String),
    #[error("registry requires authentication, which ccu does not use")]
    Authentication,
    #[error("{0} could not be read")]
    UnreadableConfig(PathBuf),
    #[error("{0} could not be parsed")]
    InvalidConfig(PathBuf),
    #[error("invalid Cargo config include in {0}")]
    ConfigInclude(PathBuf),
    #[error("{0}")]
    InvalidSetting(String),
    #[error("registry-index is unstable and not supported by ccu")]
    UnstableIndex,
    #[error("the registry key is not a string")]
    InvalidRegistryKey,
    #[error("crate name '{0}' cannot be placed in a registry index by ccu")]
    InvalidCrateName(String),
    #[error("registry {0} was not queried")]
    MissingAnswer(String),
    #[error("dependency comes from a git repository or local path")]
    Direct,
}

/// A resolved sparse registry: the index URL as configured (used for
/// fetching) and the canonical identity it is compared by.
///
/// URLs never appear in diagnostics: an index URL can carry credentials.
/// Messages name the registry and the endpoint's role instead.
#[derive(Debug, Clone)]
pub struct RegistryId {
    /// The URL exactly as configured, without the `sparse+` prefix.
    fetch: String,
    /// Scheme, host and port normalized by URL parsing, path without a
    /// trailing slash. Two spellings of one index compare equal.
    canonical: String,
}

impl PartialEq for RegistryId {
    fn eq(&self, other: &Self) -> bool {
        self.canonical == other.canonical
    }
}
impl Eq for RegistryId {}
impl std::hash::Hash for RegistryId {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.canonical.hash(state);
    }
}

/// Canonical form of an index URL, or `None` when it does not parse or is
/// not one ccu accepts. The same rule serves configured indexes and
/// Cargo.lock sources, so the two cannot disagree: credentials would let one
/// identity stand for several users, and a query or fragment would swallow
/// every endpoint path appended to the base.
fn canonical_url(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let mut canonical = format!(
        "{}://{}",
        parsed.scheme(),
        parsed.host_str()?.to_ascii_lowercase()
    );
    if let Some(port) = parsed.port() {
        canonical.push_str(&format!(":{port}"));
    }
    canonical.push_str(parsed.path().trim_end_matches('/'));
    Some(canonical)
}

impl RegistryId {
    /// Build from a `sparse+...` index URL. `None` if the URL does not parse.
    pub fn sparse(index: &str) -> Option<Self> {
        let fetch = index.strip_prefix("sparse+")?.to_string();
        let canonical = canonical_url(&fetch)?;
        Some(Self { fetch, canonical })
    }

    /// The fetch base, without a trailing slash.
    fn base(&self) -> &str {
        self.fetch.trim_end_matches('/')
    }

    /// The comparison identity.
    pub fn canonical(&self) -> &str {
        &self.canonical
    }
}

/// A reqwest error with any URL stripped, safe to print.
fn safe_error(error: reqwest::Error) -> String {
    error.without_url().to_string()
}

/// The Cargo configuration visible from one workspace root.
pub struct CargoConfig {
    files: Result<Vec<(PathBuf, toml::Table)>, RegistryUnavailable>,
}

enum ConfiguredIndex<'a> {
    Missing,
    Index(&'a str),
    Invalid(RegistryUnavailable),
}

impl CargoConfig {
    pub fn load(context_dir: &Path) -> Self {
        Self {
            files: Self::load_files(context_dir),
        }
    }

    /// An unreadable or unsupported config may contain a patch.
    pub fn may_declare_patch(&self) -> bool {
        match &self.files {
            Ok(files) => files.iter().any(|(_, table)| table.contains_key("patch")),
            Err(_) => true,
        }
    }

    /// Resolve an alternative registry using this workspace's config and the environment.
    pub fn resolve_registry(&self, name: &str) -> Result<CargoSource, RegistryUnavailable> {
        if name == "crates-io" {
            return Ok(CargoSource::CratesIo);
        }
        // Validate the files even if the environment provides an index. A
        // malformed setting in a valid file matters only if it takes effect.
        let files = self.files.as_ref().map_err(Clone::clone)?;
        let env_key = format!(
            "CARGO_REGISTRIES_{}_INDEX",
            name.to_ascii_uppercase().replace('-', "_")
        );
        let environment = std::env::var(&env_key);
        let index = match &environment {
            Ok(value) => value.as_str(),
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err(RegistryUnavailable::InvalidSetting(format!(
                    "{env_key} is not valid UTF-8"
                )));
            }
            Err(std::env::VarError::NotPresent) => match Self::configured_index(files, name) {
                ConfiguredIndex::Missing => {
                    return Err(RegistryUnavailable::Unconfigured(name.to_string()));
                }
                ConfiguredIndex::Index(index) => index,
                ConfiguredIndex::Invalid(reason) => return Err(reason),
            },
        };

        match CargoSource::from_index(index) {
            CargoSource::GitIndex => Err(RegistryUnavailable::GitIndex(name.to_string())),
            CargoSource::InvalidRegistry => Err(RegistryUnavailable::InvalidUrl(name.to_string())),
            source => Ok(source),
        }
    }

    pub fn resolve_source(
        &self,
        source: &check_updates_core::types::Source,
    ) -> Result<CargoSource, RegistryUnavailable> {
        use check_updates_core::types::Source;
        match source {
            Source::CratesIo => Ok(CargoSource::CratesIo),
            Source::CargoRegistry(name) => self.resolve_registry(name),
            Source::CargoRegistryIndex => Err(RegistryUnavailable::UnstableIndex),
            Source::InvalidCargoRegistry => Err(RegistryUnavailable::InvalidRegistryKey),
            _ => Err(RegistryUnavailable::Direct),
        }
    }

    fn load_files(context_dir: &Path) -> Result<Vec<(PathBuf, toml::Table)>, RegistryUnavailable> {
        let mut tables = Vec::new();
        for file in Self::config_files(context_dir)? {
            tables.extend(load_config_tree(file)?);
        }

        Ok(tables)
    }

    /// Cargo config files in precedence order, nearest first: `.cargo/config`
    /// (which wins over `config.toml` in the same directory) for `context_dir`
    /// and each ancestor, then Cargo home.
    fn config_files(context_dir: &Path) -> Result<Vec<PathBuf>, RegistryUnavailable> {
        let mut dirs: Vec<PathBuf> = context_dir.ancestors().map(|d| d.join(".cargo")).collect();
        let cargo_home = std::env::var_os("CARGO_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cargo")));
        if let Some(home) = cargo_home {
            dirs.push(home);
        }

        let mut seen = HashSet::new();
        let mut files = Vec::new();
        for dir in dirs {
            // `config` beats `config.toml`. A file that exists but whose metadata
            // cannot be read is an error, not a reason to fall to the next one.
            let mut chosen = None;
            for candidate in ["config", "config.toml"].map(|name| dir.join(name)) {
                match std::fs::metadata(&candidate) {
                    Ok(meta) if meta.is_file() => {
                        chosen = Some(candidate);
                        break;
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return Err(RegistryUnavailable::UnreadableConfig(candidate)),
                }
            }
            if let Some(file) = chosen {
                let identity = std::fs::canonicalize(&file).unwrap_or_else(|_| file.clone());
                if seen.insert(identity) {
                    files.push(file);
                }
            }
        }
        Ok(files)
    }

    /// The first index setting in precedence order, including malformed settings.
    fn configured_index<'a>(
        files: &'a [(PathBuf, toml::Table)],
        name: &str,
    ) -> ConfiguredIndex<'a> {
        for (file, table) in files {
            let Some(registries) = table.get("registries") else {
                continue;
            };
            let Some(registries) = registries.as_table() else {
                return ConfiguredIndex::Invalid(RegistryUnavailable::InvalidSetting(format!(
                    "[registries] in {} is not a table",
                    file.display()
                )));
            };
            let Some(registry) = registries.get(name) else {
                continue;
            };
            let Some(registry) = registry.as_table() else {
                return ConfiguredIndex::Invalid(RegistryUnavailable::InvalidSetting(format!(
                    "registries.{name} in {} is not a table",
                    file.display()
                )));
            };
            match registry.get("index") {
                None => continue,
                Some(toml::Value::String(index)) => return ConfiguredIndex::Index(index),
                Some(_) => {
                    return ConfiguredIndex::Invalid(RegistryUnavailable::InvalidSetting(format!(
                        "registries.{name}.index in {} is not a string",
                        file.display()
                    )));
                }
            }
        }
        ConfiguredIndex::Missing
    }
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum ConfigInclude {
    Path(String),
    Table {
        path: String,
        #[serde(default)]
        optional: bool,
    },
}

/// Read one discovered config and its includes, highest precedence first.
/// Keep each setting's file so callers can resolve config-relative paths.
pub(crate) fn load_config_tree(
    file: PathBuf,
) -> Result<Vec<(PathBuf, toml::Table)>, RegistryUnavailable> {
    let mut tables = Vec::new();
    read_config(file, false, &mut HashSet::new(), &mut tables)?;
    tables.reverse();
    Ok(tables)
}

fn read_config(
    file: PathBuf,
    optional: bool,
    seen: &mut HashSet<PathBuf>,
    tables: &mut Vec<(PathBuf, toml::Table)>,
) -> Result<(), RegistryUnavailable> {
    let content = match std::fs::read_to_string(&file) {
        Ok(content) => content,
        Err(error) if optional && error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(RegistryUnavailable::UnreadableConfig(file)),
    };
    let identity = std::fs::canonicalize(&file)
        .map_err(|_| RegistryUnavailable::UnreadableConfig(file.clone()))?;
    // Only the active include chain counts: a file included from two siblings is not a cycle.
    if !seen.insert(identity.clone()) {
        return Err(RegistryUnavailable::ConfigInclude(file));
    }
    // TOML errors can echo registry credentials from the offending line.
    let mut table: toml::Table = content
        .parse()
        .map_err(|_| RegistryUnavailable::InvalidConfig(file.clone()))?;
    if let Some(include) = table.remove("include") {
        let entries: Vec<ConfigInclude> = include
            .try_into()
            .map_err(|_| RegistryUnavailable::ConfigInclude(file.clone()))?;
        let directory = file
            .parent()
            .ok_or_else(|| RegistryUnavailable::ConfigInclude(file.clone()))?;
        for entry in entries {
            let (path, optional) = match entry {
                ConfigInclude::Path(path) => (path, false),
                ConfigInclude::Table { path, optional } => (path, optional),
            };
            if Path::new(&path).extension() != Some(OsStr::new("toml"))
                || path.contains(['*', '?', '[', ']', '{', '}'])
            {
                return Err(RegistryUnavailable::ConfigInclude(file));
            }
            read_config(directory.join(path), optional, seen, tables)?;
        }
    }
    seen.remove(&identity);
    tables.push((file, table));
    Ok(())
}

/// The outcome of asking one registry about one crate.
#[derive(Debug, Clone)]
pub enum RegistryCheck {
    Checked(Box<PackageInfo>),
    /// Deliberately not checked, with the reason.
    NotChecked(RegistryUnavailable),
    Failed(FetchError),
}

/// The Cargo index path for a crate name: `1/a`, `2/ab`, `3/a/abc`,
/// `ab/cd/abcd`. `None` for a name this reader will not place.
fn index_path(name: &str) -> Option<String> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    Some(match lower.len() {
        1 => format!("1/{lower}"),
        2 => format!("2/{lower}"),
        3 => format!("3/{}/{lower}", &lower[..1]),
        _ => format!("{}/{}/{lower}", &lower[..2], &lower[2..4]),
    })
}

#[derive(serde::Deserialize)]
struct IndexRecord {
    name: String,
    vers: String,
    yanked: bool,
    #[serde(default)]
    v: Option<u32>,
}

/// Build a `PackageInfo` from a sparse index file. Every line must be a
/// readable record of this crate: an unreadable newest release must not
/// leave an older one reported as latest.
fn parse_index_file(
    name: &str,
    body: &str,
    include_prerelease: bool,
) -> Result<PackageInfo, FetchError> {
    let fail = |detail: String| FetchError::new(name, FetchErrorKind::Parse, detail);
    let mut releases: HashMap<String, bool> = HashMap::new();
    let mut candidates = Vec::new();

    for line in body.lines().filter(|l| !l.trim().is_empty()) {
        let record: IndexRecord = serde_json::from_str(line)
            .map_err(|e| fail(format!("index record for '{name}' could not be read: {e}")))?;
        if !record.name.eq_ignore_ascii_case(name) {
            return Err(fail(format!(
                "index file for '{name}' contains a record for '{}'",
                record.name
            )));
        }
        if record.v.is_some_and(|v| v > 2) {
            return Err(fail(format!(
                "index record for '{name}' uses schema version {}, which ccu does not read",
                record.v.unwrap_or_default()
            )));
        }
        // A Cargo release is SemVer. core's parser also accepts PEP 440
        // shapes (`1!2.0.0`, `1.2.3.4`), which are not Cargo releases.
        let semver = semver::Version::parse(&record.vers).map_err(|_| {
            fail(format!(
                "index version {:?} for '{name}' is not a Cargo version",
                record.vers
            ))
        })?;
        // Build metadata is not release identity: 1.0.0 and 1.0.0+x are the
        // same release to Cargo.
        let release = format!(
            "{}.{}.{}-{}",
            semver.major, semver.minor, semver.patch, semver.pre
        );
        match releases.get(&release) {
            Some(yanked) if *yanked != record.yanked => {
                return Err(fail(format!(
                    "index file for '{name}' lists {} twice with different yanked flags",
                    record.vers
                )));
            }
            Some(_) => continue,
            None => {
                releases.insert(release, record.yanked);
            }
        }
        if record.yanked {
            // Even a yanked record must be readable to establish index integrity.
            Version::from_str(&record.vers).map_err(|_| {
                fail(format!(
                    "index version {:?} for '{name}' could not be read",
                    record.vers
                ))
            })?;
        }
        candidates.push((record.vers, record.yanked));
    }

    let candidates = candidates.iter().map(|(version, yanked)| Release {
        version,
        published_at: None,
        withdrawal: yanked.then_some(Withdrawal::Yanked),
    });
    package_info(Registry::Sparse, name, candidates, include_prerelease)
}

/// Reads crates from sparse registry indexes.
pub struct SparseClient {
    client: FetchClient,
    include_prerelease: bool,
}

impl SparseClient {
    pub fn new(include_prerelease: bool) -> Self {
        Self {
            client: Registry::Sparse.client(),
            include_prerelease,
        }
    }

    /// Check every crate in `names` against one registry. The registry's
    /// `config.json` is read once; if it refuses or requires authentication
    /// every crate is not checked, and if it cannot be read every crate fails.
    pub async fn check_all(
        &self,
        registry: &RegistryId,
        names: &[String],
    ) -> HashMap<String, RegistryCheck> {
        let all = |check: RegistryCheck| -> HashMap<String, RegistryCheck> {
            names.iter().map(|n| (n.clone(), check.clone())).collect()
        };

        let fail = |kind, detail: &str| Self::fail_all(names, kind, detail);
        let client = match self.client.get("config.json") {
            Ok(client) => client,
            Err(error) => return fail(error.kind, &error.detail),
        };
        let config_url = format!("{}/config.json", registry.base());
        let response = match client.get(&config_url).send().await {
            Ok(response) => response,
            Err(error) => {
                return fail(
                    classify_transport(&error),
                    &format!("config.json request failed: {}", safe_error(error)),
                );
            }
        };
        let status = response.status();
        // Cargo uses 401 from config.json to trigger an authenticated retry.
        // A 403 follows its ordinary HTTP error path.
        if status == StatusCode::UNAUTHORIZED {
            return all(RegistryCheck::NotChecked(
                RegistryUnavailable::Authentication,
            ));
        }
        if !status.is_success() {
            // A missing config is a registry failure, irrespective of package existence.
            return fail(
                classify_status(status, &[]),
                &format!("config.json returned {status}"),
            );
        }

        let config = match response.json::<serde_json::Value>().await {
            Ok(config) => config,
            Err(error) => {
                return fail(
                    classify_transport(&error),
                    &format!("config.json could not be read: {}", safe_error(error)),
                );
            }
        };
        // A registry config must be an object with a string `dl`.
        if !config.get("dl").is_some_and(serde_json::Value::is_string) {
            return fail(
                FetchErrorKind::Parse,
                "config.json is not a registry configuration object",
            );
        }
        let auth_required = match config.get("auth-required") {
            None => false,
            Some(serde_json::Value::Bool(value)) => *value,
            Some(_) => {
                return fail(
                    FetchErrorKind::Parse,
                    "config.json auth-required is not a boolean",
                );
            }
        };
        if auth_required {
            return all(RegistryCheck::NotChecked(
                RegistryUnavailable::Authentication,
            ));
        }

        // This loop implements the sparse policy of one crate request at a time.
        let mut results = HashMap::new();
        for name in names {
            let check = self.check_one(registry, name).await;
            results.insert(name.clone(), check);
        }
        results
    }

    fn fail_all(
        names: &[String],
        kind: FetchErrorKind,
        detail: &str,
    ) -> HashMap<String, RegistryCheck> {
        names
            .iter()
            .map(|n| {
                (
                    n.clone(),
                    RegistryCheck::Failed(FetchError::new(n.as_str(), kind, detail)),
                )
            })
            .collect()
    }

    async fn check_one(&self, registry: &RegistryId, name: &str) -> RegistryCheck {
        let Some(path) = index_path(name) else {
            return RegistryCheck::NotChecked(RegistryUnavailable::InvalidCrateName(
                name.to_string(),
            ));
        };
        let url = format!("{}/{path}", registry.base());
        let client = match self.client.get(name) {
            Ok(client) => client,
            Err(error) => return RegistryCheck::Failed(error),
        };
        let response = match client.get(&url).send().await {
            Ok(r) => r,
            Err(e) => {
                return RegistryCheck::Failed(FetchError::new(
                    name,
                    classify_transport(&e),
                    format!("index request for '{name}' failed: {}", safe_error(e)),
                ));
            }
        };
        let status = response.status();
        if status == StatusCode::UNAUTHORIZED {
            return RegistryCheck::NotChecked(RegistryUnavailable::Authentication);
        }
        if !status.is_success() {
            // Cargo's sparse protocol uses all three statuses for absent crate
            // entries. A failure to read config.json is a registry failure.
            let kind = classify_status(
                status,
                &[
                    StatusCode::NOT_FOUND,
                    StatusCode::GONE,
                    StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
                ],
            );
            return RegistryCheck::Failed(FetchError::new(
                name,
                kind,
                format!("'{name}' request failed with status {status}"),
            ));
        }
        match response.text().await {
            Ok(body) => match parse_index_file(name, &body, self.include_prerelease) {
                Ok(info) => RegistryCheck::Checked(Box::new(info)),
                Err(e) => RegistryCheck::Failed(e),
            },
            Err(e) => RegistryCheck::Failed(FetchError::new(
                name,
                classify_transport(&e),
                format!("'{name}': {}", safe_error(e)),
            )),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use check_updates_core::fetch::PrereleasePolicy;
    use tempfile::TempDir;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn sparse_http_errors_depend_on_the_endpoint() {
        let server = MockServer::start().await;
        for status in [403, 404, 410, 451] {
            Mock::given(method("GET"))
                .and(path(format!("/entry-{status}/config.json")))
                .and(header("cargo-protocol", "version=1"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"dl": "https://example.com/crates"})),
                )
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path(format!("/entry-{status}/3/f/foo")))
                .and(header("cargo-protocol", "version=1"))
                .respond_with(ResponseTemplate::new(status))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path(format!("/config-{status}/config.json")))
                .and(header("cargo-protocol", "version=1"))
                .respond_with(ResponseTemplate::new(status))
                .expect(1)
                .mount(&server)
                .await;
        }
        let client = SparseClient::new(false);
        let names = ["foo".to_string()];
        for (status, entry_kind) in [
            (403, FetchErrorKind::HttpStatus),
            (404, FetchErrorKind::NotFound),
            (410, FetchErrorKind::NotFound),
            (451, FetchErrorKind::NotFound),
        ] {
            for (endpoint, expected) in [
                ("entry", entry_kind),
                ("config", FetchErrorKind::HttpStatus),
            ] {
                let index = format!("sparse+{}/{endpoint}-{status}/", server.uri());
                let registry = RegistryId::sparse(&index).unwrap();
                let results = client.check_all(&registry, &names).await;
                assert!(
                    matches!(&results["foo"], RegistryCheck::Failed(error)
                        if error.kind == expected && error.detail.contains(&status.to_string())),
                    "{endpoint} {status}"
                );
            }
        }
    }

    #[test]
    fn index_paths_follow_the_cargo_layout() {
        assert_eq!(index_path("a").as_deref(), Some("1/a"));
        assert_eq!(index_path("ab").as_deref(), Some("2/ab"));
        assert_eq!(index_path("abc").as_deref(), Some("3/a/abc"));
        assert_eq!(index_path("Serde").as_deref(), Some("se/rd/serde"));
        assert_eq!(index_path("caf\u{e9}"), None);
    }

    #[test]
    fn index_file_parses_and_skips_yanked() {
        let body = r#"{"name":"foo","vers":"1.0.0","yanked":false}
{"name":"foo","vers":"1.1.0","yanked":true}
{"name":"foo","vers":"1.0.5","yanked":false,"v":2}
"#;
        let info = parse_index_file("foo", body, false).unwrap();
        assert_eq!(
            info.latest(&PrereleasePolicy::default())
                .expect("eligible release")
                .to_string(),
            "1.0.5"
        );
        assert_eq!(info.candidates(&PrereleasePolicy::default()).count(), 2);
        assert_eq!(
            info.withdrawal(&"1.1.0+build".parse().unwrap()),
            Some(Withdrawal::Yanked)
        );
    }

    #[test]
    fn prerelease_only_index_preserves_releases() {
        let body = r#"{"name":"foo","vers":"1.0.0-rc.1","yanked":false}"#;
        let info = parse_index_file("foo", body, false).expect("registry answered");
        assert!(info.latest(&PrereleasePolicy::default()).is_none());
        let info = parse_index_file("foo", body, true).expect("prereleases are enabled");
        assert_eq!(
            info.latest(&PrereleasePolicy::default())
                .expect("eligible release")
                .original,
            "1.0.0-rc.1"
        );
    }

    // An unreadable record fails the whole lookup: it might be the newest.
    #[test]
    fn any_unreadable_record_fails_the_lookup() {
        for body in [
            "{\"name\":\"foo\",\"vers\":\"1.0.0\",\"yanked\":false}\nnot json\n",
            "{\"name\":\"bar\",\"vers\":\"1.0.0\",\"yanked\":false}\n",
            "{\"name\":\"foo\",\"vers\":\"x.y\",\"yanked\":false}\n",
            "{\"name\":\"foo\",\"vers\":\"1.0.0\",\"yanked\":false,\"v\":3}\n",
            "{\"name\":\"foo\",\"vers\":\"1.0.0\",\"yanked\":false}\n{\"name\":\"foo\",\"vers\":\"1.0.0\",\"yanked\":true}\n",
        ] {
            assert!(parse_index_file("foo", body, false).is_err(), "{body}");
        }
    }

    #[test]
    fn crates_io_spellings_share_a_source() {
        for source in [
            "registry+https://github.com/rust-lang/crates.io-index",
            "sparse+https://INDEX.CRATES.IO:443/",
        ] {
            assert_eq!(
                CargoSource::from_record(Some(source)),
                CargoSource::CratesIo
            );
        }

        let root = TempDir::new().unwrap();
        std::fs::create_dir(root.path().join(".cargo")).unwrap();
        std::fs::write(
            root.path().join(".cargo/config.toml"),
            "[registries.public-spelling]\nindex = \"sparse+https://index.crates.io/\"\n",
        )
        .unwrap();
        let config = CargoConfig::load(root.path());
        assert_eq!(
            config.resolve_registry("crates-io"),
            Ok(CargoSource::CratesIo)
        );
        assert_eq!(
            config.resolve_registry("public-spelling"),
            Ok(CargoSource::CratesIo)
        );
    }

    #[test]
    fn lock_sources_match_on_canonical_sparse_identity_only() {
        let id = RegistryId::sparse("sparse+https://example.test/index/").unwrap();
        assert_eq!(
            CargoSource::Sparse(id.clone()),
            CargoSource::from_record(Some("sparse+https://example.test/index/"))
        );
        assert_eq!(
            CargoSource::Sparse(id.clone()),
            CargoSource::from_record(Some("sparse+https://example.test/index"))
        );
        assert_eq!(
            CargoSource::Sparse(id.clone()),
            CargoSource::from_record(Some("sparse+https://EXAMPLE.test:443/index/"))
        );
        assert_ne!(
            CargoSource::Sparse(id.clone()),
            CargoSource::from_record(Some("registry+https://example.test/index/"))
        );
        assert_ne!(
            CargoSource::Sparse(id.clone()),
            CargoSource::from_record(Some("sparse+https://other.test/index/"))
        );
        assert_ne!(
            CargoSource::Sparse(id.clone()),
            CargoSource::from_record(Some("sparse+https://alice@example.test/index/"))
        );
        for unusable in [
            "sparse+https://alice@example.test/index/",
            "sparse+https://example.test/index/?tenant=a",
            "sparse+https://example.test/index/#frag",
        ] {
            assert!(RegistryId::sparse(unusable).is_none(), "{unusable}");
        }
        assert_eq!(
            id,
            RegistryId::sparse("sparse+https://Example.Test/index").unwrap(),
            "two spellings of one index are one registry"
        );
    }

    #[test]
    fn index_versions_must_be_cargo_semver() {
        for vers in ["1!2.0.0", "1.2.3.4", "1.0"] {
            let body = format!("{{\"name\":\"foo\",\"vers\":\"{vers}\",\"yanked\":false}}\n");
            assert!(parse_index_file("foo", &body, false).is_err(), "{vers}");
        }
        // Build metadata is not release identity.
        let body = "{\"name\":\"foo\",\"vers\":\"1.0.0\",\"yanked\":false}\n{\"name\":\"foo\",\"vers\":\"1.0.0+b\",\"yanked\":true}\n";
        assert!(parse_index_file("foo", body, false).is_err());
    }

    #[test]
    fn wrongly_typed_registry_tables_do_not_fall_through() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("ws");
        std::fs::create_dir_all(root.join(".cargo")).unwrap();
        std::fs::create_dir_all(tmp.path().join(".cargo")).unwrap();
        std::fs::write(
            tmp.path().join(".cargo/config.toml"),
            "[registries.priv]\nindex = \"sparse+https://outer.test/\"\n",
        )
        .unwrap();
        for nearer in [
            "registries = \"invalid\"\n",
            "[registries]\npriv = \"invalid\"\n",
            "[registries.priv]\nindex = 123\n",
        ] {
            std::fs::write(root.join(".cargo/config.toml"), nearer).unwrap();
            assert!(
                matches!(
                    CargoConfig::configured_index(&CargoConfig::load(&root).files.unwrap(), "priv"),
                    ConfiguredIndex::Invalid(_)
                ),
                "{nearer}"
            );
        }
        // A broken file further out is caught even when a nearer one answers.
        std::fs::write(
            root.join(".cargo/config.toml"),
            "[registries.priv]\nindex = \"sparse+https://inner.test/\"\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join(".cargo/config.toml"),
            "include = \"x.toml\"\n",
        )
        .unwrap();
        assert!(CargoConfig::load(&root).resolve_registry("priv").is_err());
    }

    #[test]
    fn nearest_config_wins_and_config_beats_config_toml() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("ws");
        std::fs::create_dir_all(root.join(".cargo")).unwrap();
        std::fs::create_dir_all(tmp.path().join(".cargo")).unwrap();
        std::fs::write(
            tmp.path().join(".cargo/config.toml"),
            "[registries.priv]\nindex = \"sparse+https://outer.test/\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join(".cargo/config.toml"),
            "[registries.priv]\nindex = \"sparse+https://ignored.test/\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join(".cargo/config"),
            "[registries.priv]\nindex = \"sparse+https://inner.test/\"\n",
        )
        .unwrap();
        let snapshot = CargoConfig::load(&root);
        let files = snapshot.files.as_ref().unwrap();
        assert!(matches!(
            CargoConfig::configured_index(files, "priv"),
            ConfiguredIndex::Index("sparse+https://inner.test/")
        ));

        // A nearer table without `index` does not hide the outer one.
        std::fs::write(
            root.join(".cargo/config"),
            "[registries.priv]\ntoken = \"x\"\n",
        )
        .unwrap();
        assert!(matches!(
            CargoConfig::configured_index(files, "priv"),
            ConfiguredIndex::Index("sparse+https://inner.test/")
        ));
        assert!(matches!(
            CargoConfig::configured_index(&CargoConfig::load(&root).files.unwrap(), "priv"),
            ConfiguredIndex::Index("sparse+https://outer.test/")
        ));
    }

    #[test]
    fn included_registry_and_patch_use_cargo_precedence() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join(".cargo");
        std::fs::create_dir_all(dir.join("shared")).unwrap();
        let config = dir.join("config.toml");
        let includes = "include = ['early.toml', { path = 'shared/later.toml' }, { path = 'missing.toml', optional = true }]\n";
        std::fs::write(&config, includes).unwrap();
        std::fs::write(
            dir.join("early.toml"),
            "[registries.fixture]\nindex = 'sparse+https://early.test/'\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("shared/later.toml"),
            "include = ['nested.toml']\n[registries.fixture]\ntoken = 'unused'\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("shared/nested.toml"),
            "[registries.fixture]\nindex = 'sparse+https://nested.test/'\n[patch.crates-io]\nfoo = { path = '../foo' }\n",
        )
        .unwrap();

        let loaded = CargoConfig::load(tmp.path());
        assert!(loaded.may_declare_patch());
        assert!(matches!(
            CargoConfig::configured_index(&loaded.files.unwrap(), "fixture"),
            ConfiguredIndex::Index("sparse+https://nested.test/")
        ));

        std::fs::write(
            config,
            format!("{includes}[registries.fixture]\nindex = 'sparse+https://local.test/'\n"),
        )
        .unwrap();
        assert!(matches!(
            CargoConfig::configured_index(&CargoConfig::load(tmp.path()).files.unwrap(), "fixture"),
            ConfiguredIndex::Index("sparse+https://local.test/")
        ));
    }

    #[test]
    fn invalid_include_tree_cannot_supply_a_registry() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join(".cargo");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("cycle.toml"), "include = ['config.toml']\n").unwrap();
        std::fs::write(dir.join("broken.toml"), "[registries\n").unwrap();
        for include in [
            "'scalar.toml'",
            "['missing.toml']",
            "['cycle.toml']",
            "[{ path = 'broken.toml', optional = true }]",
            "[{ path = 'bad-extension', optional = true }]",
        ] {
            std::fs::write(
                dir.join("config.toml"),
                format!("include = {include}\n[registries.fixture]\nindex = 'sparse+https://local.test/'\n"),
            )
            .unwrap();
            let config = CargoConfig::load(tmp.path());
            assert!(config.resolve_registry("fixture").is_err(), "{include}");
            assert!(config.may_declare_patch(), "{include}");
        }
    }
}
