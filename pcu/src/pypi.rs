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

use crate::parsers::pep508::normalize_name;

/// Client for querying PyPI API
pub struct PyPiClient {
    client: FetchClient,
    base_url: String,
    include_prerelease: bool,
}

/// PyPI JSON API response structure
#[derive(Debug, Deserialize)]
struct PyPiResponse {
    info: PyPiInfo,
    releases: HashMap<String, Vec<PyPiRelease>>,
}

#[derive(Debug, Deserialize)]
struct PyPiInfo {
    name: String,
}

#[derive(Debug, Deserialize)]
struct PyPiRelease {
    #[allow(dead_code)]
    yanked: Option<bool>,
    /// ISO-8601 upload time. Each release file has its own; the earliest
    /// across files for a version is the de-facto release date.
    upload_time_iso_8601: Option<String>,
}

impl PyPiClient {
    pub fn new(include_prerelease: bool) -> Self {
        Self {
            client: Registry::PyPi.client(),
            base_url: "https://pypi.org/pypi".to_string(),
            include_prerelease,
        }
    }

    /// Override the PyPI JSON API base URL.
    pub fn with_index_url(mut self, url: &str) -> Self {
        self.base_url = url.trim_end_matches('/').to_string();
        self
    }

    /// Fetch package info from PyPI.
    ///
    /// Over-fetching (one full request per package, no caching) is knowingly
    /// not addressed here:
    /// the PyPI JSON API is the only endpoint that carries per-file upload
    /// times, which is what `published_at` needs, and conditional requests
    /// would need a cache store this workspace does not have. See the note on
    /// `ccu/src/cratesio.rs::get_package`.
    pub async fn get_package(
        &self,
        package: PackageId<Source, &str>,
    ) -> std::result::Result<PackageInfo, FetchError> {
        let name = package.name;
        if package.source != Source::PyPi {
            return Err(FetchError::new(
                name,
                FetchErrorKind::UnsupportedRegistry,
                "package source does not match this registry client",
            ));
        }
        let url = format!("{}/{}/json", self.base_url, name);

        let response = self.client.get(name)?.get(&url).send().await.map_err(|e| {
            FetchError::new(
                name,
                classify_transport(&e),
                format!("Failed to fetch package '{name}': {}", e.without_url()),
            )
        })?;

        let status = response.status();
        if !status.is_success() {
            let kind = classify_status(status, &[StatusCode::NOT_FOUND]);
            let detail = match kind {
                FetchErrorKind::NotFound => format!("Package '{name}' not found on PyPI"),
                FetchErrorKind::RateLimited => {
                    format!("PyPI rate-limited the request for '{name}' ({status})")
                }
                _ => format!("PyPI request for '{name}' failed with status {status}"),
            };
            return Err(FetchError::new(name, kind, detail));
        }

        let pypi_data: PyPiResponse = response.json().await.map_err(|e| {
            FetchError::new(
                name,
                classify_transport(&e),
                format!(
                    "Failed to read JSON response for '{name}': {}",
                    e.without_url()
                ),
            )
        })?;

        self.build_package_info(name, pypi_data)
    }

    /// Pure half of [`Self::get_package`], exercised against fixtures.
    fn build_package_info(
        &self,
        name: &str,
        pypi_data: PyPiResponse,
    ) -> std::result::Result<PackageInfo, FetchError> {
        let response_name = pypi_data.info.name;
        if normalize_name(&response_name) != normalize_name(name) {
            return Err(FetchError::new(
                name,
                FetchErrorKind::Parse,
                format!("PyPI returned metadata for '{response_name}' when asked for '{name}'"),
            ));
        }
        let releases = pypi_data
            .releases
            .iter()
            .filter(|(_, files)| !files.is_empty())
            .map(|(version, files)| Release {
                version,
                published_at: files
                    .iter()
                    .filter_map(|file| file.upload_time_iso_8601.as_deref())
                    .min(),
                withdrawal: files
                    .iter()
                    .all(|file| file.yanked.unwrap_or(false))
                    .then_some(Withdrawal::Yanked),
            });
        package_info(Registry::PyPi, name, releases, self.include_prerelease)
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
        let semaphore = Arc::new(Semaphore::new(Registry::PyPi.concurrency()));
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

        // Failures are reported, never fatal - including when every package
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

// Implement Clone for PyPiClient to support concurrent usage
impl Clone for PyPiClient {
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
            .and(path("/pypi/demo/json"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(FIXTURE, "application/json"))
            .expect(1)
            .mount(&server)
            .await;
        let client = PyPiClient::new(false).with_index_url(&format!("{}/pypi/", server.uri()));

        let info = client
            .get_package(PackageId {
                source: Source::PyPi,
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
            .and(path("/pypi/missing/json"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        let client = PyPiClient::new(false).with_index_url(&format!("{}/pypi", server.uri()));

        let error = client
            .get_package(PackageId {
                source: Source::PyPi,
                name: "missing",
            })
            .await
            .unwrap_err();
        assert_eq!(error.kind, FetchErrorKind::NotFound);
        assert_eq!(error.package, "missing");
    }

    fn parse_fixture(json: &str) -> PyPiResponse {
        serde_json::from_str(json).expect("fixture parses")
    }

    const FIXTURE: &str = r#"{
        "info": { "name": "demo" },
        "releases": {
            "1.0.0": [ { "yanked": false, "upload_time_iso_8601": "2024-01-01T00:00:00Z" } ],
            "1.1.0b1": [ { "yanked": false, "upload_time_iso_8601": "2024-02-01T00:00:00Z" } ],
            "0.9.0": [ { "yanked": true, "upload_time_iso_8601": "2023-01-01T00:00:00Z" } ]
        }
    }"#;

    #[test]
    fn fixture_latest_excludes_prerelease_by_default() {
        let client = PyPiClient::new(false);
        let info = client
            .build_package_info("demo", parse_fixture(FIXTURE))
            .expect("builds");
        assert_eq!(
            info.latest(&PrereleasePolicy::default())
                .expect("eligible release")
                .original,
            "1.0.0"
        );
        assert!(
            info.candidates(&PrereleasePolicy::default())
                .all(|v| !v.is_prerelease())
        );
    }

    #[test]
    fn package_identity_uses_pypi_name_normalization() {
        let client = PyPiClient::new(false);
        let json = r#"{
            "info": { "name": "Demo.Project" },
            "releases": { "1.0.0": [ { "yanked": false } ] }
        }"#;
        client
            .build_package_info("demo_project", parse_fixture(json))
            .expect("equivalent names");
        let error = client
            .build_package_info("another-project", parse_fixture(json))
            .expect_err("unrelated package");
        assert_eq!(error.kind, FetchErrorKind::Parse);
    }

    #[test]
    fn fixture_yanked_release_is_retained_but_ineligible() {
        let client = PyPiClient::new(false);
        let info = client
            .build_package_info("demo", parse_fixture(FIXTURE))
            .expect("builds");
        assert!(
            !info
                .candidates(&PrereleasePolicy::default())
                .any(|v| v.original == "0.9.0")
        );
        assert_eq!(
            info.withdrawal(&"0.9".parse().expect("valid version")),
            Some(Withdrawal::Yanked)
        );
    }

    #[test]
    fn fixture_unparseable_versions_are_an_error() {
        let client = PyPiClient::new(false);
        let json = r#"{
            "info": { "name": "demo" },
            "releases": { "not-a-version": [ { "yanked": false, "upload_time_iso_8601": null } ] }
        }"#;
        let err = client
            .build_package_info("demo", parse_fixture(json))
            .expect_err("no usable versions");
        assert_eq!(err.kind, FetchErrorKind::NoUsableVersions);
        assert!(!err.kind.is_missing());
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
            classify_status(StatusCode::SERVICE_UNAVAILABLE, &[StatusCode::NOT_FOUND]),
            FetchErrorKind::ServerError
        );
    }

    #[tokio::test]
    async fn test_get_packages_concurrent() {
        let server = MockServer::start().await;
        for name in ["demo", "other"] {
            Mock::given(method("GET"))
                .and(path(format!("/pypi/{name}/json")))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_raw(FIXTURE.replace("demo", name), "application/json"),
                )
                .expect(1)
                .mount(&server)
                .await;
        }
        let client = PyPiClient::new(false).with_index_url(&format!("{}/pypi", server.uri()));
        let packages = vec!["demo".to_string(), "other".to_string()]
            .into_iter()
            .map(|name| PackageId {
                source: Source::PyPi,
                name,
            })
            .collect::<Vec<_>>();
        let progress_calls = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&progress_calls);

        let results = client
            .get_packages(&packages, move |_, total| {
                assert_eq!(total, 2);
                calls.fetch_add(1, Ordering::SeqCst);
            })
            .await
            .unwrap();

        assert!(results.failures.is_empty());
        assert_eq!(results.packages.len(), 2);
        for name in packages {
            assert_eq!(
                results.packages[&name.name]
                    .latest(&PrereleasePolicy::default())
                    .expect("eligible release")
                    .original,
                "1.0.0"
            );
        }
        assert_eq!(progress_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn test_prerelease_filtering() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/pypi/demo/json"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(FIXTURE, "application/json"))
            .expect(2)
            .mount(&server)
            .await;
        let url = format!("{}/pypi", server.uri());

        let stable = PyPiClient::new(false)
            .with_index_url(&url)
            .get_package(PackageId {
                source: Source::PyPi,
                name: "demo",
            })
            .await
            .unwrap();
        let prerelease = PyPiClient::new(true)
            .with_index_url(&url)
            .get_package(PackageId {
                source: Source::PyPi,
                name: "demo",
            })
            .await
            .unwrap();

        assert_eq!(
            stable
                .latest(&PrereleasePolicy::default())
                .expect("eligible release")
                .original,
            "1.0.0"
        );
        assert_eq!(
            prerelease
                .latest(&PrereleasePolicy::default())
                .expect("eligible release")
                .original,
            "1.1.0b1"
        );
    }
}
