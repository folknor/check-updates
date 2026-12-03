//! Shared HTTP policy and registry release selection.

use std::collections::BTreeMap;
use std::time::Duration;

use crate::version::RequirementSyntax;
use crate::{PackageInfo, Version};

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
    /// Versions exist but all are prereleases and `--pre-release` is off.
    NoStableVersions,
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
            Self::NoStableVersions => "no_stable_versions",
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
    /// CLI error envelopes currently expose the diagnostic through `detail`.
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

    /// Attribute the failure to a non-default registry.
    #[must_use]
    pub fn in_registry(mut self, registry: &str) -> Self {
        self.registry = Some(registry.to_string());
        self
    }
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
    pub fn concurrency(self) -> usize {
        match self {
            Self::CratesIo => 5,
            Self::Sparse => 1,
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

/// An eligible registry release and its optional publication date.
pub struct Release<'a> {
    pub version: &'a str,
    pub published_at: Option<&'a str>,
}

/// Select the highest eligible release and retain dates for installed prereleases.
/// Callers supply the releases admitted by their endpoint's schema and metadata.
/// The shared comparison parser accepts multiple ecosystems' version syntax, so
/// it cannot validate the schema of a specific registry.
/// An unreadable eligible release makes the latest version unproven.
/// This constructor applies the registry client's prerelease setting before
/// any dependency is known. Project resolution needs the unfiltered candidates
/// and the setting, including when the registry has only prereleases. Global
/// callers currently rely on `versions` and `latest` reflecting this filter.
/// Adapters omit withdrawn releases here, so reporting a withdrawn installed
/// version needs withdrawal metadata from the adapter alongside the candidates.
pub fn package_info<'a>(
    registry: Registry,
    name: &str,
    response_name: String,
    releases: impl IntoIterator<Item = Release<'a>>,
    include_prerelease: bool,
) -> Result<PackageInfo, FetchError> {
    let syntax = match registry {
        Registry::CratesIo | Registry::Sparse => RequirementSyntax::Cargo,
        Registry::Npm => RequirementSyntax::Npm,
        Registry::PyPi => RequirementSyntax::Python,
    };
    let mut versions: Vec<Version> = Vec::new();
    let mut published_at = BTreeMap::new();
    let mut unreadable = Vec::new();
    for release in releases {
        match release.version.parse::<Version>() {
            Ok(version) => {
                if let Some(date) = release.published_at {
                    published_at.insert(syntax.release_key(&version), date.to_string());
                }
                versions.push(version);
            }
            Err(_) => unreadable.push(release.version),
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
    versions.sort();
    let latest_stable = versions
        .iter()
        .rfind(|version| !version.is_prerelease())
        .cloned();
    if !include_prerelease {
        versions.retain(|version| !version.is_prerelease());
    }
    let latest = versions.last().cloned().ok_or_else(|| {
        FetchError::new(
            name,
            FetchErrorKind::NoStableVersions,
            format!(
                "No stable versions found for '{name}' (use --pre-release to include pre-releases)"
            ),
        )
    })?;
    Ok(PackageInfo {
        name: response_name,
        versions,
        latest,
        latest_stable,
        published_at,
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
        });
        let error = package_info(Registry::Npm, "demo", "demo".to_string(), releases, false)
            .expect_err("latest is unproven");
        assert_eq!(error.kind, FetchErrorKind::Parse);
        assert!(error.detail.contains("not-a-version"));
        assert_eq!(error.unreadable_versions, ["not-a-version"]);
    }
}
