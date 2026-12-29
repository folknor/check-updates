//! Shared HTTP policy and registry release selection.

use std::num::NonZeroUsize;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use straumr_http::http::HeaderValue;
use straumr_http::straumr_tls::{SystemTrust, tls::Trust};
use straumr_http::{
    BlockingClient, BlockingResponse, BufferedBytes, ClientLimits, Config, ErrorKind,
    NonZeroDuration, Redirect, Request, TlsPolicy,
};
use straumr_proxy::{HttpConnector, ProxyConnector, Resolver, SettingsSource};

pub use straumr_http::StatusCode;

use crate::Version;
use crate::version::RequirementSyntax;

/// The whole request: connecting, redirects and the last byte of the body.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

const MAX_REDIRECTS: NonZeroUsize = NonZeroUsize::new(10).expect("ten is not zero");

/// Largest decoded response. Full npm metadata for a package with a long
/// history runs to tens of megabytes.
const MAX_RESPONSE_BYTES: u64 = 512 * 1024 * 1024;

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

/// Why a request got no usable answer. The text names no URL, so it is safe
/// to print for a private registry.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{detail}")]
pub struct TransportError {
    pub kind: FetchErrorKind,
    detail: String,
}

impl From<straumr_http::Error> for TransportError {
    fn from(error: straumr_http::Error) -> Self {
        let kind = if error.is_timeout() {
            FetchErrorKind::Timeout
        } else if matches!(error.kind(), ErrorKind::Decode | ErrorKind::Json) {
            FetchErrorKind::Parse
        } else {
            FetchErrorKind::Network
        };
        // Each error describes its own layer only.
        let mut detail = error.to_string();
        let mut source = std::error::Error::source(&error);
        while let Some(cause) = source {
            detail.push_str(&format!(": {cause}"));
            source = cause.source();
        }
        Self { kind, detail }
    }
}

pub fn classify_status(status: StatusCode, absent: &[StatusCode]) -> FetchErrorKind {
    if absent.contains(&status) {
        FetchErrorKind::NotFound
    } else if status == StatusCode::TOO_MANY_REQUESTS {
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
        let header = match self {
            Self::Sparse => Some(("cargo-protocol", "version=1")),
            Self::Npm => Some(("accept", "application/json")),
            Self::CratesIo | Self::PyPi => None,
        };
        FetchClient::new(&user_agent, header)
    }
}

fn cargo_user_agent() -> String {
    let version = env!("CARGO_PKG_VERSION");
    format!("cargo-check-updates/{version} (https://github.com/folknor/check-updates)")
}

/// The certificate authorities this machine trusts, read once per process.
fn system_trust() -> Result<SystemTrust, String> {
    static TRUST: OnceLock<Result<SystemTrust, String>> = OnceLock::new();
    TRUST
        .get_or_init(|| {
            SystemTrust::new()
                .map_err(|error| format!("system root certificates are unavailable: {error}"))
        })
        .clone()
}

fn build_client(user_agent: &str) -> Result<BlockingClient, String> {
    let tls = TlsPolicy::with_trust(Trust::system(&system_trust()?));
    // Only the proxy environment variables count, not desktop settings.
    let resolver = Resolver::builder()
        .settings(SettingsSource::Disabled)
        .build();
    let proxies = ProxyConnector::new(resolver)
        .with_timeout(REQUEST_TIMEOUT)
        .with_proxy_tls(tls.clone())
        .with_origin_tls(tls);
    let config = Config {
        limits: ClientLimits {
            buffered_body: BufferedBytes(MAX_RESPONSE_BYTES),
            ..ClientLimits::default()
        },
        connect_timeout: NonZeroDuration::new(REQUEST_TIMEOUT)
            .expect("request timeout is positive"),
        total_timeout: REQUEST_TIMEOUT,
        connector: Arc::new(HttpConnector::new(proxies).forward_http()),
        redirects: Redirect::Follow(MAX_REDIRECTS),
        user_agent: Some(HeaderValue::from_str(user_agent).map_err(|error| error.to_string())?),
        ..Config::default()
    };
    BlockingClient::try_new(config).map_err(|error| TransportError::from(error).to_string())
}

/// A pooled HTTP client; clones share connections. Retains a construction
/// failure for callers with infallible constructors.
#[derive(Clone)]
pub struct FetchClient {
    client: Result<BlockingClient, String>,
    header: Option<(&'static str, &'static str)>,
    timeout: Duration,
}

impl FetchClient {
    pub fn github() -> Self {
        Self::new(&cargo_user_agent(), None)
    }

    fn new(user_agent: &str, header: Option<(&'static str, &'static str)>) -> Self {
        Self {
            client: build_client(user_agent),
            header,
            timeout: REQUEST_TIMEOUT,
        }
    }

    /// Request `url`, blocking until the response head arrives. Any status is
    /// a response, including a redirect that was not followed.
    pub fn get(&self, url: &str) -> Result<Response, TransportError> {
        let client = self.client.as_ref().map_err(|error| TransportError {
            kind: FetchErrorKind::Network,
            detail: format!("Could not initialize HTTP client: {error}"),
        })?;
        let started = Instant::now();
        let error = match self.send(client, url, self.timeout) {
            Ok(response) => return Ok(response),
            Err(error) => error,
        };
        // A server may close an idle pooled connection just as a request
        // starts on it. That says nothing about the server, and a GET is safe
        // to repeat, so it gets one more try in the time that is left.
        let closed_while_idle = error.connection_reused() == Some(true)
            && matches!(
                error.kind(),
                ErrorKind::ConnectionClosed | ErrorKind::Transport | ErrorKind::Truncated
            );
        let left = self.timeout.saturating_sub(started.elapsed());
        if closed_while_idle && !left.is_zero() {
            return Ok(self.send(client, url, left)?);
        }
        Err(error.into())
    }

    fn send(
        &self,
        client: &BlockingClient,
        url: &str,
        timeout: Duration,
    ) -> straumr_http::Result<Response> {
        let mut request = Request::get(url)?;
        if let Some((name, value)) = self.header {
            request = request.header(name, value)?;
        }
        request.timeout = Some(timeout);
        client.send(request).map(Response)
    }
}

/// A response whose body has not been read yet.
pub struct Response(BlockingResponse);

impl Response {
    pub fn status(&self) -> StatusCode {
        self.0.status
    }

    pub fn header(&self, name: &str) -> Option<&[u8]> {
        self.0.headers.get(name).map(HeaderValue::as_bytes)
    }

    pub fn text(self) -> Result<String, TransportError> {
        Ok(self.0.text()?)
    }

    pub fn json<T: serde::de::DeserializeOwned>(self) -> Result<T, TransportError> {
        Ok(self.0.json()?)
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
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread;

    /// Read one request head, returning its lines, or `None` at end of stream.
    fn read_head(stream: &mut BufReader<TcpStream>) -> Option<Vec<String>> {
        let mut head = Vec::new();
        loop {
            let mut line = String::new();
            if stream.read_line(&mut line).expect("read request") == 0 {
                return None;
            }
            let line = line.trim_end();
            if line.is_empty() {
                return Some(head);
            }
            head.push(line.to_ascii_lowercase());
        }
    }

    fn accept(listener: &TcpListener) -> BufReader<TcpStream> {
        let stream = listener.accept().expect("accept connection").0;
        // A client that does not do as the test expects fails it, not hangs it.
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set read timeout");
        BufReader::new(stream)
    }

    fn reply(stream: &mut BufReader<TcpStream>, status: &str, body: &str) {
        let length = body.len();
        write!(
            stream.get_mut(),
            "HTTP/1.1 {status}\r\ncontent-length: {length}\r\n\r\n{body}"
        )
        .expect("write response");
    }

    fn listen() -> (TcpListener, String) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let url = format!("http://{}", listener.local_addr().expect("local address"));
        (listener, url)
    }

    #[test]
    fn requests_identify_the_tool_and_follow_redirects() {
        let (listener, url) = listen();
        let server = thread::spawn(move || {
            let mut stream = accept(&listener);
            let first = read_head(&mut stream).expect("first request");
            reply(
                &mut stream,
                "302 Found\r\nconnection: close\r\nlocation: /moved",
                "",
            );
            drop(stream);
            let mut stream = accept(&listener);
            let second = read_head(&mut stream).expect("redirected request");
            reply(&mut stream, "200 OK", "{\"found\":true}");
            (first, second)
        });
        let response = Registry::Sparse
            .client()
            .get(&format!("{url}/start"))
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value = response.json().expect("JSON body");
        assert_eq!(body["found"], true);

        let (first, second) = server.join().expect("server finished");
        assert!(first[0].starts_with("get /start "));
        assert!(second[0].starts_with("get /moved "));
        for head in [first, second] {
            assert!(head.iter().any(|line| line == "cargo-protocol: version=1"));
            assert!(
                head.iter()
                    .any(|line| line.starts_with("user-agent: cargo-check-updates/"))
            );
        }
    }

    #[test]
    fn a_pooled_connection_closed_by_the_server_is_retried_once() {
        let (listener, url) = listen();
        let server = thread::spawn(move || {
            let mut stream = accept(&listener);
            read_head(&mut stream).expect("first request");
            reply(&mut stream, "200 OK", "one");
            // Take the second request and hang up without an answer.
            read_head(&mut stream).expect("second request");
            drop(stream);
            let mut stream = accept(&listener);
            read_head(&mut stream).expect("retried request");
            reply(&mut stream, "200 OK", "two");
        });
        let client = FetchClient::github();
        for expected in ["one", "two"] {
            let response = client.get(&url).expect("response");
            assert_eq!(response.text().expect("body"), expected);
        }
        server.join().expect("server finished");
    }

    #[test]
    fn transport_failures_are_classified() {
        let (listener, url) = listen();
        let server = thread::spawn(move || {
            let mut stream = accept(&listener);
            read_head(&mut stream).expect("request");
            reply(&mut stream, "200 OK", "not json");
            read_head(&mut stream).expect("request left unanswered");
            // Hold the connection until the client gives up on it.
            read_head(&mut stream);
        });
        let mut client = FetchClient::github();
        let error = client
            .get(&url)
            .expect("response")
            .json::<serde_json::Value>()
            .expect_err("invalid JSON");
        assert_eq!(error.kind, FetchErrorKind::Parse);

        client.timeout = Duration::from_millis(200);
        let error = client.get(&url).err().expect("no answer");
        assert_eq!(error.kind, FetchErrorKind::Timeout);
        server.join().expect("server finished");

        // The listener is gone, so nothing accepts connections there now.
        let error = client.get(&url).err().expect("refused");
        assert_eq!(error.kind, FetchErrorKind::Network);
        assert!(!error.to_string().contains(&url));
    }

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
    fn construction_failure_is_reported_by_each_request() {
        let client = FetchClient {
            client: Err("TLS initialization failed".to_string()),
            header: None,
            timeout: REQUEST_TIMEOUT,
        };
        for _ in 0..2 {
            let error = client
                .get("https://example.com")
                .err()
                .expect("client failed to build");
            assert_eq!(error.kind, FetchErrorKind::Network);
            assert!(error.to_string().contains("TLS initialization failed"));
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
