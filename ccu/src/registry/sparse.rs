//! Reading crate releases from sparse registry indexes.
//!
//! One run shares a single request budget across every sparse index it
//! queries, so several indexes on one host never multiply the load placed
//! on it. Each index's `config.json` gates its crate requests.

use super::{RegistryCheck, RegistryUnavailable};
use crate::source::RegistryId;
use check_updates_core::fetch::{
    FetchClient, FetchError, FetchErrorKind, Registry, Release, Withdrawal, classify_status,
    classify_transport, package_info,
};
use check_updates_core::{PackageInfo, Version};
use reqwest::StatusCode;
use std::collections::{BTreeSet, HashMap};
use std::str::FromStr;
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

/// A reqwest error with any URL stripped, safe to print.
fn safe_error(error: reqwest::Error) -> String {
    error.without_url().to_string()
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

/// What an index's `config.json` decided for every crate requested from it.
enum Gate {
    Open,
    Closed(RegistryUnavailable),
    Failed(FetchErrorKind, String),
}

/// Answers per sparse index, then per crate name.
pub type SparseAnswers = HashMap<RegistryId, HashMap<String, RegistryCheck>>;

/// Reads crates from sparse registry indexes.
#[derive(Clone)]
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

    /// Check every crate against its index. Each index's `config.json` is
    /// read once; if it refuses or requires authentication every crate of
    /// that index is not checked, and if it cannot be read every crate fails.
    ///
    /// Every request in the call, configs and crates across all indexes,
    /// shares one budget of `Registry::Sparse.concurrency()` requests in
    /// flight, each holding its permit until its body is read. Every planned
    /// `(index, crate)` gets exactly one answer, and `tick` is called once per
    /// answer as it is recorded, so a progress bar sized to the planned
    /// crates finishes exactly.
    pub async fn check_all(
        &self,
        indexes: HashMap<RegistryId, BTreeSet<String>>,
        tick: impl Fn(u64),
    ) -> SparseAnswers {
        // Keys are unique by type, so every planned lookup is answered once.
        let indexes: Vec<_> = indexes.into_iter().collect();
        let budget = Arc::new(Semaphore::new(Registry::Sparse.concurrency()));
        let mut answers: SparseAnswers = HashMap::new();

        let mut gates = JoinSet::new();
        for (position, (registry, _)) in indexes.iter().enumerate() {
            let client = self.clone();
            let registry = registry.clone();
            let budget = Arc::clone(&budget);
            gates.spawn(async move {
                let _permit = budget.acquire_owned().await;
                (position, client.gate(&registry).await)
            });
        }
        let mut open = Vec::new();
        while let Some(joined) = gates.join_next().await {
            // A task that panicked loses its position; the final sweep below
            // settles every crate of its index as a failed lookup.
            let Ok((position, gate)) = joined else {
                continue;
            };
            let (registry, names) = &indexes[position];
            let settled = answers.entry(registry.clone()).or_default();
            for name in names {
                let answer = match &gate {
                    Gate::Open => break,
                    Gate::Closed(reason) => RegistryCheck::NotChecked(reason.clone()),
                    Gate::Failed(kind, detail) => {
                        RegistryCheck::Failed(FetchError::new(name.as_str(), *kind, detail))
                    }
                };
                settled.insert(name.clone(), answer);
            }
            if matches!(gate, Gate::Open) {
                open.push(position);
                continue;
            }
            tick(names.len() as u64);
        }

        let mut lookups = JoinSet::new();
        open.sort_unstable();
        for position in open {
            let (registry, names) = &indexes[position];
            for name in names {
                let client = self.clone();
                let registry = registry.clone();
                let name = name.clone();
                let budget = Arc::clone(&budget);
                lookups.spawn(async move {
                    let _permit = budget.acquire_owned().await;
                    let check = client.check_one(&registry, &name).await;
                    (registry, name, check)
                });
            }
        }
        while let Some(joined) = lookups.join_next().await {
            let Ok((registry, name, check)) = joined else {
                continue;
            };
            answers.entry(registry).or_default().insert(name, check);
            tick(1);
        }

        // Settle anything a panicked or cancelled task left unanswered.
        for (registry, names) in &indexes {
            let settled = answers.entry(registry.clone()).or_default();
            for name in names {
                if !settled.contains_key(name) {
                    settled.insert(
                        name.clone(),
                        RegistryCheck::Failed(FetchError::new(
                            name.as_str(),
                            FetchErrorKind::TaskFailed,
                            format!("lookup for '{name}' did not complete"),
                        )),
                    );
                    tick(1);
                }
            }
        }
        answers
    }

    /// Read the index's `config.json` and decide whether its crates may be
    /// requested.
    async fn gate(&self, registry: &RegistryId) -> Gate {
        let client = match self.client.get("config.json") {
            Ok(client) => client,
            Err(error) => return Gate::Failed(error.kind, error.detail),
        };
        let config_url = format!("{}/config.json", registry.base());
        let response = match client.get(&config_url).send().await {
            Ok(response) => response,
            Err(error) => {
                return Gate::Failed(
                    classify_transport(&error),
                    format!("config.json request failed: {}", safe_error(error)),
                );
            }
        };
        let status = response.status();
        // Cargo uses 401 from config.json to trigger an authenticated retry.
        // A 403 follows its ordinary HTTP error path.
        if status == StatusCode::UNAUTHORIZED {
            return Gate::Closed(RegistryUnavailable::Authentication);
        }
        if !status.is_success() {
            // A missing config is a registry failure, irrespective of package existence.
            return Gate::Failed(
                classify_status(status, &[]),
                format!("config.json returned {status}"),
            );
        }

        let config = match response.json::<serde_json::Value>().await {
            Ok(config) => config,
            Err(error) => {
                return Gate::Failed(
                    classify_transport(&error),
                    format!("config.json could not be read: {}", safe_error(error)),
                );
            }
        };
        // A registry config must be an object with a string `dl`.
        if !config.get("dl").is_some_and(serde_json::Value::is_string) {
            return Gate::Failed(
                FetchErrorKind::Parse,
                "config.json is not a registry configuration object".to_string(),
            );
        }
        match config.get("auth-required") {
            None | Some(serde_json::Value::Bool(false)) => Gate::Open,
            Some(serde_json::Value::Bool(true)) => {
                Gate::Closed(RegistryUnavailable::Authentication)
            }
            Some(_) => Gate::Failed(
                FetchErrorKind::Parse,
                "config.json auth-required is not a boolean".to_string(),
            ),
        }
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
    use std::sync::atomic::{AtomicU64, Ordering};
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
        let names = BTreeSet::from(["foo".to_string()]);
        let mut indexes = HashMap::new();
        let mut expectations = Vec::new();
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
                indexes.insert(registry.clone(), names.clone());
                expectations.push((registry, status, endpoint, expected));
            }
        }
        // All indexes in one call: answers stay keyed by index even though
        // their requests run concurrently.
        let ticks = AtomicU64::new(0);
        let results = client
            .check_all(indexes, |n| {
                ticks.fetch_add(n, Ordering::Relaxed);
            })
            .await;
        assert_eq!(ticks.load(Ordering::Relaxed), expectations.len() as u64);
        for (registry, status, endpoint, expected) in expectations {
            assert!(
                matches!(&results[&registry]["foo"], RegistryCheck::Failed(error)
                    if error.kind == expected && error.detail.contains(&status.to_string())),
                "{endpoint} {status}"
            );
        }
    }

    #[tokio::test]
    async fn gated_and_answered_crates_each_tick_once() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/open/config.json"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"dl": "https://example.com/crates"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        for name in ["aaaa", "bbbb", "cccc"] {
            Mock::given(method("GET"))
                .and(path(format!("/open/{}/{}/{name}", &name[..2], &name[2..4])))
                .respond_with(ResponseTemplate::new(200).set_body_string(format!(
                    "{{\"name\":\"{name}\",\"vers\":\"1.0.0\",\"yanked\":false}}\n"
                )))
                .expect(1)
                .mount(&server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path("/private/config.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"dl": "https://example.com/crates", "auth-required": true}),
            ))
            .expect(1)
            .mount(&server)
            .await;
        let open = RegistryId::sparse(&format!("sparse+{}/open/", server.uri())).unwrap();
        let private = RegistryId::sparse(&format!("sparse+{}/private", server.uri())).unwrap();
        let names = |list: &[&str]| {
            list.iter()
                .map(|n| (*n).to_string())
                .collect::<BTreeSet<_>>()
        };
        let ticks = AtomicU64::new(0);
        let results = SparseClient::new(false)
            .check_all(
                HashMap::from([
                    (open.clone(), names(&["aaaa", "bbbb", "cccc", "bad.name"])),
                    (private.clone(), names(&["aaaa", "dddd"])),
                ]),
                |n| {
                    ticks.fetch_add(n, Ordering::Relaxed);
                },
            )
            .await;
        assert_eq!(ticks.load(Ordering::Relaxed), 6);
        for name in ["aaaa", "bbbb", "cccc"] {
            assert!(matches!(results[&open][name], RegistryCheck::Checked(_)));
        }
        assert!(matches!(
            results[&open]["bad.name"],
            RegistryCheck::NotChecked(RegistryUnavailable::InvalidCrateName(_))
        ));
        for name in ["aaaa", "dddd"] {
            assert!(matches!(
                results[&private][name],
                RegistryCheck::NotChecked(RegistryUnavailable::Authentication)
            ));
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
    fn index_versions_must_be_cargo_semver() {
        for vers in ["1!2.0.0", "1.2.3.4", "1.0"] {
            let body = format!("{{\"name\":\"foo\",\"vers\":\"{vers}\",\"yanked\":false}}\n");
            assert!(parse_index_file("foo", &body, false).is_err(), "{vers}");
        }
        // Build metadata is not release identity.
        let body = "{\"name\":\"foo\",\"vers\":\"1.0.0\",\"yanked\":false}\n{\"name\":\"foo\",\"vers\":\"1.0.0+b\",\"yanked\":true}\n";
        assert!(parse_index_file("foo", body, false).is_err());
    }
}
