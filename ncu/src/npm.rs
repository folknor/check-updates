use check_updates_core::PackageInfo;
use check_updates_core::fetch::{
    FetchClient, Registry, Release, Withdrawal, classify_status, classify_transport, package_info,
};
use check_updates_core::types::{PackageId, Source};
use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Semaphore;

pub use check_updates_core::fetch::{FetchError, FetchErrorKind};

const NPM_REGISTRY: &str = "https://registry.npmjs.org";

/// Percent-encode a package name for use as a single registry path segment.
///
/// `@scope/name` was interpolated raw, which happens to work against
/// registry.npmjs.org but is not the documented form and breaks on stricter
/// mirrors and proxies. The documented form is `@scope%2Fname`; only the `/`
/// inside a scoped name needs encoding, every other character npm permits in
/// a package name is already path-safe.
fn encode_package_name(name: &str) -> String {
    name.replace('/', "%2F")
}

#[derive(Debug, Deserialize)]
struct NpmPackageResponse {
    name: String,
    versions: Option<HashMap<String, NpmRelease>>,
    /// Release timestamps are strings. The package-wide `unpublished`
    /// entry can be an object.
    #[serde(default)]
    time: HashMap<String, Value>,
}

#[derive(Debug, Deserialize)]
struct NpmRelease {
    deprecated: Option<String>,
}

#[derive(Clone)]
pub struct NpmClient {
    client: FetchClient,
    base_url: String,
    include_prerelease: bool,
}

impl NpmClient {
    pub fn new(include_prerelease: bool) -> Self {
        Self {
            client: Registry::Npm.client(),
            base_url: NPM_REGISTRY.to_string(),
            include_prerelease,
        }
    }

    /// Override the registry API base URL.
    pub fn with_base_url(mut self, url: &str) -> Self {
        self.base_url = url.trim_end_matches('/').to_string();
        self
    }

    /// Get package info from npm registry.
    ///
    /// Over-fetching (the full packument per package, no caching) is knowingly
    /// not addressed here.
    /// The abbreviated packument (`Accept:
    /// application/vnd.npm.install-v1+json`) is far smaller but omits the
    /// `time` map, which is exactly what `published_at` - and therefore the
    /// release-date column - is built from. Dropping to it would trade a
    /// user-visible feature for bandwidth. Conditional requests need a cache
    /// store this workspace does not have; see
    /// `ccu/src/registry/cratesio.rs::get_package`.
    pub async fn get_package(
        &self,
        package: PackageId<Source, &str>,
    ) -> std::result::Result<PackageInfo, FetchError> {
        let name = package.name;
        if package.source != Source::Npm {
            return Err(FetchError::new(
                name,
                FetchErrorKind::UnsupportedRegistry,
                "package source does not match this registry client",
            ));
        }
        let url = format!("{}/{}", self.base_url, encode_package_name(name));

        let response = self
            .client
            .get(name)?
            .get(&url)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|e| {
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
                FetchErrorKind::NotFound => {
                    format!("The npm registry returned {status} for '{name}' without credentials")
                }
                FetchErrorKind::RateLimited => {
                    format!("The npm registry rate-limited the request for '{name}' ({status})")
                }
                _ => format!("npm registry request for '{name}' failed with status {status}"),
            };
            return Err(FetchError::new(name, kind, detail));
        }

        let data: NpmPackageResponse = response.json().await.map_err(|e| {
            FetchError::new(
                name,
                classify_transport(&e),
                format!(
                    "Failed to read npm response for '{name}': {}",
                    e.without_url()
                ),
            )
        })?;

        self.build_package_info(name, data)
    }

    /// Pure half of [`Self::get_package`], exercised against fixtures.
    fn build_package_info(
        &self,
        name: &str,
        data: NpmPackageResponse,
    ) -> std::result::Result<PackageInfo, FetchError> {
        if data.name != name {
            return Err(FetchError::new(
                name,
                FetchErrorKind::Parse,
                format!(
                    "npm returned metadata for '{}' when asked for '{name}'",
                    data.name
                ),
            ));
        }
        if data.versions.as_ref().is_none_or(HashMap::is_empty)
            && data.time.get("unpublished").is_some_and(Value::is_object)
        {
            return Err(FetchError::new(
                name,
                FetchErrorKind::NotFound,
                format!("The npm registry reports '{name}' was unpublished"),
            ));
        }
        let versions = data.versions.ok_or_else(|| {
            FetchError::new(
                name,
                FetchErrorKind::Parse,
                format!("npm response for '{name}' is missing the versions map"),
            )
        })?;
        // npm uses an empty deprecation message to undo a deprecation.
        let releases = versions.iter().map(|(version, release)| Release {
            version,
            published_at: data.time.get(version).and_then(Value::as_str),
            withdrawal: release
                .deprecated
                .as_deref()
                .filter(|message| !message.is_empty())
                .map(|_| Withdrawal::Deprecated),
        });
        // Only eligible entries in the versions map can supply update targets.
        package_info(Registry::Npm, name, releases, self.include_prerelease)
    }

    /// Get multiple packages concurrently with progress callback and rate limiting
    pub async fn get_packages(
        &self,
        packages: &[PackageId<Source, String>],
        progress_callback: impl Fn(usize, usize) + Send + Sync + 'static,
    ) -> Vec<(String, std::result::Result<PackageInfo, FetchError>)> {
        let total = packages.len();
        let progress_callback = Arc::new(progress_callback);
        let semaphore = Arc::new(Semaphore::new(Registry::Npm.concurrency()));
        // Completions arrive out of order under the semaphore, so
        // report a real completion count, not a spawn index.
        let completed = Arc::new(AtomicUsize::new(0));

        let mut tasks = Vec::new();

        for package in packages {
            let client = self.clone();
            let package = package.clone();
            let semaphore = Arc::clone(&semaphore);
            let callback = Arc::clone(&progress_callback);
            let completed = Arc::clone(&completed);

            let task = tokio::spawn(async move {
                let _permit = semaphore.acquire().await.expect("semaphore closed");
                let result = client
                    .get_package(PackageId {
                        source: package.source,
                        name: &package.name,
                    })
                    .await;
                callback(completed.fetch_add(1, Ordering::SeqCst) + 1, total);
                (package.name, result)
            });

            tasks.push(task);
        }

        // Zipping with the requests keeps the package name available even when the
        // task panicked (this used to be the literal "unknown").
        let mut results = Vec::new();
        for (package, task) in packages.iter().zip(tasks) {
            let name = &package.name;
            match task.await {
                Ok(result) => results.push(result),
                Err(e) => results.push((
                    name.clone(),
                    Err(FetchError::new(
                        name.clone(),
                        FetchErrorKind::TaskFailed,
                        format!("Task for '{name}' failed: {e}"),
                    )),
                )),
            }
        }

        results
    }
}

/// The known public npm endpoints used by npm and Yarn.
pub(crate) fn is_public_registry_host(url: &reqwest::Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && matches!(
            url.host_str(),
            Some("registry.npmjs.org" | "registry.yarnpkg.com")
        )
        && url.port().is_none()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use check_updates_core::fetch::PrereleasePolicy;
    use check_updates_core::version::RequirementSyntax;

    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn test_get_package() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/packages/demo"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(PRERELEASE_LATEST, "application/json"),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = NpmClient::new(false).with_base_url(&format!("{}/packages/", server.uri()));

        let info = client
            .get_package(PackageId {
                source: Source::Npm,
                name: "demo",
            })
            .await
            .unwrap();
        assert_eq!(
            info.latest(&PrereleasePolicy::default())
                .expect("eligible release")
                .original,
            "1.5.0"
        );
    }

    #[tokio::test]
    async fn test_get_package_not_found() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/packages/missing"))
            .respond_with(ResponseTemplate::new(404))
            .expect(1)
            .mount(&server)
            .await;
        let client = NpmClient::new(false).with_base_url(&format!("{}/packages", server.uri()));

        let error = client
            .get_package(PackageId {
                source: Source::Npm,
                name: "missing",
            })
            .await
            .unwrap_err();
        assert_eq!(error.kind, FetchErrorKind::NotFound);
        assert_eq!(error.package, "missing");
        assert!(error.detail.contains("without credentials"));
    }

    fn fixture(json: &str) -> NpmPackageResponse {
        serde_json::from_str(json).expect("fixture parses")
    }

    const PRERELEASE_LATEST: &str = r#"{
        "name": "demo",
        "dist-tags": { "latest": "2.0.0-rc.1" },
        "versions": { "1.4.0": {}, "1.5.0": {}, "2.0.0-rc.1": {} },
        "time": {
            "1.5.0": "2024-03-01T00:00:00Z",
            "2.0.0-rc.1": "2024-04-01T00:00:00Z"
        }
    }"#;

    #[test]
    fn prerelease_dist_tag_is_not_used_as_latest_without_pre_flag() {
        let client = NpmClient::new(false);
        let info = client
            .build_package_info("demo", fixture(PRERELEASE_LATEST))
            .expect("builds");
        // Without `-p`, latest must stay inside the filtered set.
        assert_eq!(
            info.latest(&PrereleasePolicy::default())
                .expect("eligible release")
                .original,
            "1.5.0"
        );
        assert!(
            !RequirementSyntax::Npm.is_prerelease(
                info.latest(&PrereleasePolicy::default())
                    .expect("eligible release")
            )
        );
    }

    #[test]
    fn prerelease_is_reachable_as_latest_with_pre_flag() {
        let client = NpmClient::new(true);
        let info = client
            .build_package_info("demo", fixture(PRERELEASE_LATEST))
            .expect("builds");
        assert_eq!(
            info.latest(&PrereleasePolicy::default())
                .expect("eligible release")
                .original,
            "2.0.0-rc.1"
        );
    }

    #[test]
    fn stable_tag_does_not_cap_the_target_when_prereleases_are_requested() {
        // `-p -uf` must be able to reach a prerelease that
        // is newer than the `latest` tag.
        let client = NpmClient::new(true);
        let json = r#"{
            "name": "demo",
            "dist-tags": { "latest": "1.5.0" },
            "versions": { "1.5.0": {}, "2.0.0-beta.2": {} },
            "time": {}
        }"#;
        let info = client
            .build_package_info("demo", fixture(json))
            .expect("builds");
        assert_eq!(
            info.latest(&PrereleasePolicy::default())
                .expect("eligible release")
                .original,
            "2.0.0-beta.2"
        );
    }

    #[test]
    fn stable_tag_does_not_cap_the_target_below_a_higher_stable_release() {
        // A backport can leave the tag pointing below the highest stable release.
        let client = NpmClient::new(false);
        let json = r#"{
            "name": "demo",
            "dist-tags": { "latest": "1.5.0" },
            "versions": { "1.4.0": {}, "1.5.0": {}, "2.1.0": {} },
            "time": {}
        }"#;
        let info = client
            .build_package_info("demo", fixture(json))
            .expect("builds");
        assert_eq!(
            info.latest(&PrereleasePolicy::default())
                .expect("eligible release")
                .original,
            "2.1.0"
        );
        assert!(
            !RequirementSyntax::Npm.is_prerelease(
                info.latest(&PrereleasePolicy::default())
                    .expect("eligible release")
            )
        );
    }

    #[test]
    fn dist_tags_are_ignored_for_update_targets() {
        for tags in [
            "",
            r#""dist-tags": {"latest": "99.0.0"},"#,
            r#""dist-tags": {"latest": "invalid version"},"#,
        ] {
            let json = format!(r#"{{"name": "demo", {tags} "versions": {{"1.0.0": {{}}}}}}"#);
            let info = NpmClient::new(false)
                .build_package_info("demo", fixture(&json))
                .expect("published version");
            assert_eq!(
                info.latest(&PrereleasePolicy::default())
                    .expect("eligible release")
                    .original,
                "1.0.0"
            );
        }
    }

    #[test]
    fn deprecated_releases_are_excluded_from_update_candidates() {
        let json = r#"{
            "name": "demo",
            "dist-tags": { "latest": "3.0.0" },
            "versions": {
                "1.0.0": {},
                "1.1.0": {"deprecated": ""},
                "2.0.0-rc.1": {"deprecated": "do not use"},
                "3.0.0": {"deprecated": "accidental release"}
            }
        }"#;
        for include_prerelease in [false, true] {
            let info = NpmClient::new(include_prerelease)
                .build_package_info("demo", fixture(json))
                .expect("eligible releases");
            assert_eq!(
                info.latest(&PrereleasePolicy::default())
                    .expect("eligible release")
                    .original,
                "1.1.0"
            );
            assert_eq!(info.candidates(&PrereleasePolicy::default()).count(), 2);
        }

        let only_deprecated = r#"{
            "name": "demo",
            "versions": {"3.0.0": {"deprecated": "accidental release"}}
        }"#;
        let info = NpmClient::new(false)
            .build_package_info("demo", fixture(only_deprecated))
            .expect("deprecated release is retained");
        assert!(info.latest(&PrereleasePolicy::default()).is_none());
        assert_eq!(
            info.withdrawal(&"3.0.0".parse().expect("valid version")),
            Some(Withdrawal::Deprecated)
        );
    }

    #[test]
    fn unpublished_packument_reports_unpublished() {
        let json = r#"{
            "name": "demo",
            "time": {"unpublished": {"time": "2024-04-01T00:00:00Z"}}
        }"#;
        let client = NpmClient::new(false);
        let error = client
            .build_package_info("demo", fixture(json))
            .expect_err("package was unpublished");
        assert_eq!(error.kind, FetchErrorKind::NotFound);
        assert!(error.detail.contains("was unpublished"));

        let error = client
            .build_package_info("demo", fixture(r#"{"name": "demo"}"#))
            .expect_err("missing versions without an unpublish record");
        assert_eq!(error.kind, FetchErrorKind::Parse);
    }

    #[test]
    fn no_parseable_version_is_an_error_not_zero_zero_zero() {
        // This used to yield latest = 0.0.0 and render
        // as "All dependencies are up to date!".
        let client = NpmClient::new(false);
        let json = r#"{
            "name": "demo",
            "dist-tags": {},
            "versions": { "not-a-version": {}, "also bad": {} },
            "time": {}
        }"#;
        let err = client
            .build_package_info("demo", fixture(json))
            .expect_err("no usable versions");
        assert_eq!(err.kind, FetchErrorKind::NoUsableVersions);
        assert!(!err.kind.is_missing());
        assert_eq!(err.package, "demo");
    }

    #[test]
    fn only_prereleases_reports_no_stable_rather_than_a_bogus_latest() {
        let client = NpmClient::new(false);
        let json = r#"{
            "name": "demo",
            "dist-tags": { "latest": "1.0.0-rc.1" },
            "versions": { "1.0.0-rc.1": {} },
            "time": {}
        }"#;
        let info = client
            .build_package_info("demo", fixture(json))
            .expect("registry answered");
        assert!(info.latest(&PrereleasePolicy::default()).is_none());
    }

    #[test]
    fn publish_dates_are_mapped_from_the_time_field() {
        let client = NpmClient::new(false);
        let info = client
            .build_package_info("demo", fixture(PRERELEASE_LATEST))
            .expect("builds");
        assert_eq!(
            info.published_at(&"1.5.0".parse().expect("valid version")),
            Some("2024-03-01T00:00:00Z")
        );
        assert_eq!(
            info.published_at(&"2.0.0-rc.1".parse().expect("valid version")),
            Some("2024-04-01T00:00:00Z")
        );
    }

    #[test]
    fn scoped_names_are_percent_encoded_in_the_path() {
        // The documented registry form is `@scope%2Fname`; stricter mirrors
        // reject the raw slash.
        assert_eq!(encode_package_name("@scope/name"), "@scope%2Fname");
        assert_eq!(encode_package_name("express"), "express");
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
            classify_status(StatusCode::INTERNAL_SERVER_ERROR, &[StatusCode::NOT_FOUND]),
            FetchErrorKind::ServerError
        );
    }
}
