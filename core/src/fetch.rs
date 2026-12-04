//! Shared HTTP policy and registry release selection.

use std::time::Duration;

use crate::Version;
use crate::version::RequirementSyntax;

/// Why a registry fetch failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchErrorKind {
    /// The registry reported the package absent to this client.
    NotFound,
    /// The service rate-limited the request.
    RateLimited,
    /// 5xx: the registry is broken, the package may well exist.
    ServerError,
    /// Any other non-success status.
    HttpStatus,
    /// The request timed out.
    Timeout,
    /// The HTTP client could not be built or the request or body transfer failed.
    Network,
    /// The registry response could not be interpreted.
    Parse,
    /// The registry answered, but not one version string was usable.
    NoUsableVersions,
    /// The worker task panicked or was cancelled.
    TaskFailed,
    /// The request names a source outside this registry client.
    UnsupportedRegistry,
}

impl FetchErrorKind {
    /// Whether the registry reported the package absent to this client.
    pub fn is_missing(self) -> bool {
        matches!(self, Self::NotFound)
    }

    /// Stable machine-readable tag for the `--json` envelope.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::RateLimited => "rate_limited",
            Self::ServerError => "server_error",
            Self::HttpStatus => "http_status",
            Self::Timeout => "timeout",
            Self::Network => "network",
            Self::Parse => "parse",
            Self::NoUsableVersions => "no_usable_versions",
            Self::TaskFailed => "task_failed",
            Self::UnsupportedRegistry => "registry_unsupported",
        }
    }
}

/// A classified fetch failure that always carries the package it belongs to.
#[derive(Debug, Clone)]
pub struct FetchError {
    pub package: String,
    /// The configured name of a non-default registry, when available.
    pub registry: Option<String>,
    pub kind: FetchErrorKind,
    pub detail: String,
    /// Unreadable eligible version strings retained by the common release parser.
    /// The JSON error includes the full list when it is non-empty.
    pub unreadable_versions: Vec<String>,
}

impl FetchError {
    pub fn new(
        package: impl Into<String>,
        kind: FetchErrorKind,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            package: package.into(),
            registry: None,
            kind,
            detail: detail.into(),
            unreadable_versions: Vec::new(),
        }
    }

    pub fn json_error(&self) -> FetchErrorReport<'_> {
        FetchErrorReport {
            package: &self.package,
            kind: self.kind.as_str(),
            message: &self.detail,
            registry: self.registry.as_deref(),
            unreadable_versions: &self.unreadable_versions,
        }
    }

    /// Attribute the failure to a non-default registry.
    #[must_use]
    pub fn in_registry(mut self, registry: &str) -> Self {
        self.registry = Some(registry.to_string());
        self
    }
}

#[derive(serde::Serialize)]
pub struct FetchErrorReport<'a> {
    package: &'a str,
    kind: &'static str,
    message: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    registry: Option<&'a str>,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    unreadable_versions: &'a [String],
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.detail)
    }
}

impl std::error::Error for FetchError {}

/// Classify errors from sending a request or consuming its response.
pub fn classify_transport(err: &reqwest::Error) -> FetchErrorKind {
    if err.is_timeout() {
        FetchErrorKind::Timeout
    } else if err.is_decode() {
        FetchErrorKind::Parse
    } else {
        FetchErrorKind::Network
    }
}

pub fn classify_status(
    status: reqwest::StatusCode,
    absent: &[reqwest::StatusCode],
) -> FetchErrorKind {
    if absent.contains(&status) {
        FetchErrorKind::NotFound
    } else if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        FetchErrorKind::RateLimited
    } else if status.is_server_error() {
        FetchErrorKind::ServerError
    } else {
        FetchErrorKind::HttpStatus
    }
}

/// Client policy for each registry endpoint.
#[derive(Clone, Copy)]
pub enum Registry {
    CratesIo,
    Sparse,
    Npm,
    PyPi,
}

impl Registry {
    /// Requests in flight at once against this registry. For sparse indexes
    /// the budget is shared by every index in a run, since several indexes
    /// can live on one host.
    pub fn concurrency(self) -> usize {
        match self {
            Self::CratesIo => 5,
            Self::Sparse => 4,
            Self::Npm | Self::PyPi => 10,
        }
    }

    pub fn client(self) -> FetchClient {
        let version = env!("CARGO_PKG_VERSION");
        let user_agent = match self {
            Self::CratesIo | Self::Sparse => cargo_user_agent(),
            Self::Npm => format!("node-check-updates/{version}"),
            Self::PyPi => format!("python-check-updates/{version}"),
        };
        let mut headers = reqwest::header::HeaderMap::new();
        if matches!(self, Self::Sparse) {
            headers.insert(
                "cargo-protocol",
                reqwest::header::HeaderValue::from_static("version=1"),
            );
        }
        FetchClient::new(user_agent, headers)
    }
}

fn cargo_user_agent() -> String {
    let version = env!("CARGO_PKG_VERSION");
    format!("cargo-check-updates/{version} (https://github.com/folknor/check-updates)")
}

/// Retains a construction failure for callers with infallible constructors.
#[derive(Clone)]
pub struct FetchClient(Result<reqwest::Client, String>);

impl FetchClient {
    pub fn github() -> Self {
        Self::new(cargo_user_agent(), reqwest::header::HeaderMap::new())
    }

    fn new(user_agent: String, headers: reqwest::header::HeaderMap) -> Self {
        Self(
            reqwest::Client::builder()
                .user_agent(user_agent)
                .default_headers(headers)
                .timeout(Duration::from_secs(30))
                .build()
                .map_err(|error| error.without_url().to_string()),
        )
    }

    pub fn get(&self, package: &str) -> Result<&reqwest::Client, FetchError> {
        self.0.as_ref().map_err(|error| {
            FetchError::new(
                package,
                FetchErrorKind::Network,
                format!("Could not initialize HTTP client: {error}"),
            )
        })
    }
}

/// Why a registry release is excluded from update targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Withdrawal {
    Yanked,
    Deprecated,
}

impl Withdrawal {
    pub fn marker(self) -> &'static str {
        match self {
            Self::Yanked => "[installed release yanked]",
            Self::Deprecated => "[installed release deprecated]",
        }
    }
}

/// Registry metadata before version parsing.
pub struct Release<'a> {
    pub version: &'a str,
    pub published_at: Option<&'a str>,
    pub withdrawal: Option<Withdrawal>,
}

#[derive(Debug, Clone)]
struct ParsedRelease {
    version: Version,
    published_at: Option<String>,
    withdrawal: Option<Withdrawal>,
}

/// A non-empty registry answer ordered by ecosystem release precedence.
#[derive(Debug, Clone)]
pub struct Releases {
    entries: Vec<ParsedRelease>,
    syntax: RequirementSyntax,
    include_prerelease: bool,
}

/// Prerelease eligibility for a particular installed version and declaration.
#[derive(Default)]
pub struct PrereleasePolicy<'a> {
    anchors: [Option<&'a Version>; 3],
}

impl<'a> PrereleasePolicy<'a> {
    pub fn new(
        installed: Option<&'a Version>,
        declared: Option<&'a Version>,
        upper: Option<&'a Version>,
    ) -> Self {
        Self {
            anchors: [installed, declared, upper],
        }
    }

    fn admits(&self, version: &Version, syntax: RequirementSyntax) -> bool {
        !syntax.is_prerelease(version)
            || self.anchors.iter().flatten().any(|anchor| {
                syntax.is_prerelease(anchor)
                    && anchor.epoch == version.epoch
                    && anchor
                        .release
                        .iter()
                        .rev()
                        .skip_while(|part| **part == 0)
                        .eq(version.release.iter().rev().skip_while(|part| **part == 0))
            })
    }
}

impl Releases {
    pub fn candidates<'a>(
        &'a self,
        policy: &'a PrereleasePolicy<'_>,
    ) -> impl DoubleEndedIterator<Item = &'a Version> + 'a {
        self.entries
            .iter()
            .filter_map(move |entry| self.is_candidate(entry, policy).then_some(&entry.version))
    }

    pub fn latest(&self, policy: &PrereleasePolicy<'_>) -> Option<&Version> {
        // Keep the policy borrow independent of the returned release.
        self.entries
            .iter()
            .rfind(|entry| self.is_candidate(entry, policy))
            .map(|entry| &entry.version)
    }

    fn is_candidate(&self, entry: &ParsedRelease, policy: &PrereleasePolicy<'_>) -> bool {
        entry.withdrawal.is_none()
            && (self.include_prerelease || policy.admits(&entry.version, self.syntax))
    }

    pub(crate) fn syntax(&self) -> RequirementSyntax {
        self.syntax
    }

    /// Releases equal to `version` under the same ordering that sorted them.
    fn matching(&self, version: &Version) -> std::slice::Iter<'_, ParsedRelease> {
        let start = self
            .entries
            .partition_point(|entry| self.syntax.compare(&entry.version, version).is_lt());
        let end = start
            + self.entries[start..]
                .partition_point(|entry| self.syntax.compare(&entry.version, version).is_eq());
        self.entries[start..end].iter()
    }

    pub fn published_at(&self, version: &Version) -> Option<&str> {
        self.matching(version)
            .filter_map(|entry| entry.published_at.as_deref())
            .min()
    }

    pub fn withdrawal(&self, version: &Version) -> Option<Withdrawal> {
        let mut matching = self.matching(version);
        let first = matching.next()?.withdrawal?;
        matching
            .all(|entry| entry.withdrawal == Some(first))
            .then_some(first)
    }
}

/// Parse registry releases before the caller applies its prerelease policy.
/// An unreadable release that could supply a target makes latest unproven.
pub fn package_info<'a>(
    registry: Registry,
    name: &str,
    releases: impl IntoIterator<Item = Release<'a>>,
    include_prerelease: bool,
) -> Result<Releases, FetchError> {
    let syntax = match registry {
        Registry::CratesIo | Registry::Sparse => RequirementSyntax::Cargo,
        Registry::Npm => RequirementSyntax::Npm,
        Registry::PyPi => RequirementSyntax::Python,
    };
    let mut versions = Vec::new();
    let mut unreadable = Vec::new();
    for release in releases {
        match release.version.parse::<Version>() {
            Ok(version) => versions.push(ParsedRelease {
                version,
                published_at: release.published_at.map(str::to_owned),
                withdrawal: release.withdrawal,
            }),
            Err(_) if release.withdrawal.is_none() => unreadable.push(release.version),
            Err(_) => {}
        }
    }
    if versions.is_empty() || !unreadable.is_empty() {
        unreadable.sort_unstable();
        let sample = &unreadable[..unreadable.len().min(3)];
        let (kind, detail) = if versions.is_empty() {
            let detail = if unreadable.is_empty() {
                format!("No usable versions for '{name}' (0 unreadable)")
            } else {
                format!(
                    "No usable versions for '{name}' ({} unreadable, including {sample:?})",
                    unreadable.len()
                )
            };
            (FetchErrorKind::NoUsableVersions, detail)
        } else {
            (
                FetchErrorKind::Parse,
                format!(
                    "Latest version for '{name}' is unproven: {} unreadable release(s), including {sample:?}",
                    unreadable.len(),
                ),
            )
        };
        let mut error = FetchError::new(name, kind, detail);
        error.unreadable_versions = unreadable.into_iter().map(str::to_owned).collect();
        return Err(error);
    }
    versions.sort_by(|left, right| {
        syntax
            .compare(&left.version, &right.version)
            .then_with(|| left.version.original.cmp(&right.version.original))
    });
    Ok(Releases {
        entries: versions,
        syntax,
        include_prerelease,
    })
}

#[cfg(test)]
mod tests {
    use reqwest::StatusCode;

    use super::*;

    #[test]
    fn absence_depends_on_the_endpoint() {
        assert_eq!(
            classify_status(StatusCode::NOT_FOUND, &[StatusCode::NOT_FOUND]),
            FetchErrorKind::NotFound
        );
        assert_eq!(
            classify_status(StatusCode::NOT_FOUND, &[]),
            FetchErrorKind::HttpStatus
        );
        assert_eq!(
            classify_status(StatusCode::TOO_MANY_REQUESTS, &[]),
            FetchErrorKind::RateLimited
        );
        assert_eq!(
            classify_status(StatusCode::SERVICE_UNAVAILABLE, &[]),
            FetchErrorKind::ServerError
        );
    }

    #[test]
    fn construction_failure_is_attributed_to_each_package() {
        let client = FetchClient(Err("TLS initialization failed".to_string()));
        for package in ["one", "two"] {
            let error = client.get(package).expect_err("client failed to build");
            assert_eq!(error.package, package);
            assert_eq!(error.kind, FetchErrorKind::Network);
            assert!(error.detail.contains("TLS initialization failed"));
        }
    }

    #[test]
    fn a_readable_release_cannot_prove_latest_if_another_is_unreadable() {
        let releases = ["1.0.0", "not-a-version"].map(|version| Release {
            version,
            published_at: None,
            withdrawal: None,
        });
        let error =
            package_info(Registry::Npm, "demo", releases, false).expect_err("latest is unproven");
        assert_eq!(error.kind, FetchErrorKind::Parse);
        assert!(error.detail.contains("not-a-version"));
        assert_eq!(error.unreadable_versions, ["not-a-version"]);
    }
}
