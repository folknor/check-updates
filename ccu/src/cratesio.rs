use anyhow::Result;
use check_updates_core::PackageInfo;
use check_updates_core::fetch::{
    FetchClient, Registry, Release, Withdrawal, classify_status, classify_transport, package_info,
};
use check_updates_core::types::{PackageId, Source};
use reqwest::StatusCode;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Semaphore;

pub use check_updates_core::fetch::{FetchError, FetchErrorKind};

#[derive(Debug, Deserialize)]
struct CrateVersion {
    num: String,
    yanked: bool,
    /// ISO-8601 publish timestamp from crates.io
    created_at: Option<String>,
}

/// Client for querying crates.io API
pub struct CratesIoClient {
    client: FetchClient,
    base_url: String,
    include_prerelease: bool,
}

/// crates.io API response for a single crate
#[derive(Debug, Deserialize)]
struct CrateResponse {
    #[serde(rename = "crate")]
    crate_info: CrateInfo,
    versions: Vec<CrateVersion>,
}

#[derive(Debug, Deserialize)]
struct CrateInfo {
    name: String,
}

impl CratesIoClient {
    pub fn new(include_prerelease: bool) -> Self {
        Self {
            client: Registry::CratesIo.client(),
            base_url: "https://crates.io/api/v1/crates".to_string(),
            include_prerelease,
        }
    }

    /// Override the registry API base URL.
    pub fn with_base_url(mut self, url: &str) -> Self {
        self.base_url = url.trim_end_matches('/').to_string();
        self
    }

    /// Fetch package info from crates.io.
    ///
    /// Over-fetching (one full request per crate, no caching) is knowingly
    /// not addressed here.
    /// `/api/v1/crates/{name}` returns the whole version history and we only
    /// need `num`, `yanked` and `created_at`. The lighter alternatives each
    /// cost more than they save right now: the sparse index
    /// (`index.crates.io/{a}/{b}/{name}`) has a different shape, no publish
    /// dates at all, and its own path rules for short names; `/versions` is
    /// still the full list. Conditional requests need a cache store that does
    /// not exist in this workspace - that is a new module plus a cache
    /// eviction policy, not a change to this file. Revisit together, not
    /// piecemeal.
    pub async fn get_package(
        &self,
        package: PackageId<Source, &str>,
    ) -> std::result::Result<PackageInfo, FetchError> {
        let name = package.name;
        if package.source != Source::CratesIo {
            return Err(FetchError::new(
                name,
                FetchErrorKind::UnsupportedRegistry,
                "package source does not match this registry client",
            ));
        }
        let url = format!("{}/{}", self.base_url, name);

        let response = self.client.get(name)?.get(&url).send().await.map_err(|e| {
            FetchError::new(
                name,
                classify_transport(&e),
                format!("Failed to fetch crate '{name}': {}", e.without_url()),
            )
        })?;

        let status = response.status();
        if !status.is_success() {
            // A 403 reports forbidden access and does not establish rate
            // limiting. The shared policy recognizes an explicit 429.
            let kind = classify_status(status, &[StatusCode::NOT_FOUND]);
            let detail = match kind {
                FetchErrorKind::NotFound => format!("Crate '{name}' not found on crates.io"),
                FetchErrorKind::RateLimited => {
                    format!("crates.io rate-limited the request for '{name}' ({status})")
                }
                _ => format!("crates.io request for '{name}' failed with status {status}"),
            };
            return Err(FetchError::new(name, kind, detail));
        }

        let crate_data: CrateResponse = response.json().await.map_err(|e| {
            FetchError::new(
                name,
                classify_transport(&e),
                format!(
                    "Failed to read JSON response for '{name}': {}",
                    e.without_url()
                ),
            )
        })?;

        self.build_package_info(name, crate_data)
    }

    /// Pure half of [`Self::get_package`], so it can be exercised against
    /// fixtures without touching the network.
    fn build_package_info(
        &self,
        name: &str,
        crate_data: CrateResponse,
    ) -> std::result::Result<PackageInfo, FetchError> {
        let response_name = crate_data.crate_info.name;
        if !response_name
            .replace('_', "-")
            .eq_ignore_ascii_case(&name.replace('_', "-"))
        {
            return Err(FetchError::new(
                name,
                FetchErrorKind::Parse,
                format!(
                    "crates.io returned metadata for '{response_name}' when asked for '{name}'"
                ),
            ));
        }
        let releases = crate_data.versions.iter().map(|release| Release {
            version: &release.num,
            published_at: release.created_at.as_deref(),
            withdrawal: release.yanked.then_some(Withdrawal::Yanked),
        });
        package_info(Registry::CratesIo, name, releases, self.include_prerelease)
    }

    /// Fetch multiple packages concurrently
    pub async fn get_packages(
        &self,
        requests: &[PackageId<Source, String>],
        progress_callback: impl Fn(usize, usize) + Send + Sync + 'static,
    ) -> Result<GetPackagesResult> {
        let total = requests.len();
        let progress_callback = Arc::new(progress_callback);

        // Limit concurrent requests to avoid overwhelming the server
        // crates.io has rate limits, so be conservative
        let semaphore = Arc::new(Semaphore::new(Registry::CratesIo.concurrency()));
        // Completions arrive out of order under the semaphore, so
        // the spawn index is not a completion count. Count completions.
        let completed = Arc::new(AtomicUsize::new(0));

        let mut tasks = Vec::new();

        for package in requests {
            let client = self.clone();
            let package = package.clone();
            let callback = Arc::clone(&progress_callback);
            let semaphore = Arc::clone(&semaphore);
            let completed = Arc::clone(&completed);

            let task = tokio::spawn(async move {
                // Acquire semaphore permit
                let _permit = semaphore.acquire().await.expect("semaphore closed");

                let result = client
                    .get_package(PackageId {
                        source: package.source,
                        name: &package.name,
                    })
                    .await;

                // Call progress callback
                callback(completed.fetch_add(1, Ordering::SeqCst) + 1, total);

                (package.name, result)
            });

            tasks.push(task);
        }

        // Wait for all tasks to complete. Zipping with the requests keeps the
        // package name available even when the task itself panicked
        // (this used to be recorded as the literal "unknown").
        let mut packages = HashMap::new();
        let mut failures: Vec<FetchError> = Vec::new();

        for (package, task) in requests.iter().zip(tasks) {
            let name = &package.name;
            match task.await {
                Ok((name, Ok(package_info))) => {
                    packages.insert(name, package_info);
                }
                Ok((_, Err(e))) => failures.push(e),
                Err(e) => failures.push(FetchError::new(
                    name.clone(),
                    FetchErrorKind::TaskFailed,
                    format!("Task for '{name}' failed: {e}"),
                )),
            }
        }

        // Failures are reported, never fatal - including when every crate
        // failed. A partial failure already returned its results with the
        // failures alongside them, and making the total case an error meant the
        // same event was handled under two opposite policies: one dependency
        // unreachable produced a report, all of them produced no report at all.
        // The caller turns each failure into a `check_failed` row, which says
        // more than an aborted run does.
        Ok(GetPackagesResult { packages, failures })
    }
}

/// Result of fetching multiple packages
#[derive(Debug, Clone)]
pub struct GetPackagesResult {
    pub packages: HashMap<String, PackageInfo>,
    /// Classified failures, one per package that could not be checked.
    pub failures: Vec<FetchError>,
}

// Implement Clone for CratesIoClient to support concurrent usage
impl Clone for CratesIoClient {
    fn clone(&self) -> Self {
        Self {
            client: self.client.clone(),
            base_url: self.base_url.clone(),
            include_prerelease: self.include_prerelease,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use check_updates_core::fetch::PrereleasePolicy;

    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn test_get_package() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/crates/demo"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(FIXTURE, "application/json"))
            .expect(1)
            .mount(&server)
            .await;
        let client =
            CratesIoClient::new(false).with_base_url(&format!("{}/api/v1/crates/", server.uri()));

        let info = client
            .get_package(PackageId {
                source: Source::CratesIo,
                name: "demo",
            })
            .await
            .unwrap();
        assert_eq!(
            info.latest(&PrereleasePolicy::default())
                .expect("eligible release")
                .original,
            "1.0.0"
        );
    }

    #[tokio::test]
    async fn test_get_package_not_found() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/crates/missing"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        let client =
            CratesIoClient::new(false).with_base_url(&format!("{}/api/v1/crates", server.uri()));

        let error = client
            .get_package(PackageId {
                source: Source::CratesIo,
                name: "missing",
            })
            .await
            .unwrap_err();
        assert_eq!(error.kind, FetchErrorKind::NotFound);
        assert_eq!(error.package, "missing");
    }

    fn parse_fixture(json: &str) -> CrateResponse {
        serde_json::from_str(json).expect("fixture parses")
    }

    const FIXTURE: &str = r#"{
        "crate": { "name": "demo" },
        "versions": [
            { "num": "1.0.0", "yanked": false, "created_at": "2024-01-01T00:00:00Z" },
            { "num": "1.1.0-beta.1", "yanked": false, "created_at": "2024-02-01T00:00:00Z" },
            { "num": "0.9.0", "yanked": true, "created_at": "2023-01-01T00:00:00Z" }
        ]
    }"#;

    #[test]
    fn fixture_latest_excludes_prerelease_by_default() {
        let client = CratesIoClient::new(false);
        let info = client
            .build_package_info("demo", parse_fixture(FIXTURE))
            .expect("builds");
        assert_eq!(
            info.latest(&PrereleasePolicy::default())
                .expect("eligible release")
                .original,
            "1.0.0"
        );
        assert_eq!(info.candidates(&PrereleasePolicy::default()).count(), 1);
        assert_eq!(
            info.withdrawal(&"0.9.0".parse().expect("valid version")),
            Some(Withdrawal::Yanked)
        );
        assert_eq!(
            info.published_at(&"1.0.0".parse().expect("valid version")),
            Some("2024-01-01T00:00:00Z")
        );
    }

    #[test]
    fn fixture_latest_includes_prerelease_when_asked() {
        let client = CratesIoClient::new(true);
        let info = client
            .build_package_info("demo", parse_fixture(FIXTURE))
            .expect("builds");
        assert_eq!(
            info.latest(&PrereleasePolicy::default())
                .expect("eligible release")
                .original,
            "1.1.0-beta.1"
        );
    }

    #[test]
    fn fixture_unparseable_versions_are_an_error_not_a_zero() {
        let client = CratesIoClient::new(false);
        let json = r#"{
            "crate": { "name": "demo" },
            "versions": [ { "num": "not-a-version", "yanked": false, "created_at": null } ]
        }"#;
        let err = client
            .build_package_info("demo", parse_fixture(json))
            .expect_err("no usable versions");
        assert_eq!(err.kind, FetchErrorKind::NoUsableVersions);
        assert!(!err.kind.is_missing());
    }

    #[test]
    fn fixture_only_prereleases_reports_no_stable() {
        let client = CratesIoClient::new(false);
        let json = r#"{
            "crate": { "name": "demo" },
            "versions": [ { "num": "1.0.0-rc.1", "yanked": false, "created_at": null } ]
        }"#;
        let info = client
            .build_package_info("demo", parse_fixture(json))
            .expect("registry answered");
        assert!(info.latest(&PrereleasePolicy::default()).is_none());
    }

    #[test]
    fn status_classification_separates_missing_from_transient() {
        assert_eq!(
            classify_status(StatusCode::NOT_FOUND, &[StatusCode::NOT_FOUND]),
            FetchErrorKind::NotFound
        );
        assert_eq!(
            classify_status(StatusCode::TOO_MANY_REQUESTS, &[StatusCode::NOT_FOUND]),
            FetchErrorKind::RateLimited
        );
        assert_eq!(
            classify_status(StatusCode::BAD_GATEWAY, &[StatusCode::NOT_FOUND]),
            FetchErrorKind::ServerError
        );
        assert_eq!(
            classify_status(StatusCode::UNAUTHORIZED, &[StatusCode::NOT_FOUND]),
            FetchErrorKind::HttpStatus
        );
        assert_eq!(
            classify_status(StatusCode::FORBIDDEN, &[StatusCode::NOT_FOUND]),
            FetchErrorKind::HttpStatus
        );
    }
}
