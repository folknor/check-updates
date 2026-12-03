use crate::registry::CargoSource;
use anyhow::{Context, Result};
use check_updates_core::Version;
use check_updates_core::fetch::{
    FetchClient, FetchError, FetchErrorKind, classify_status, classify_transport,
};
use check_updates_core::global::{CommandLine, UpgradeCommand, Verdict};
use reqwest::Url;
use serde::Serialize;
use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;

/// Source of a globally installed cargo crate
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(tag = "source", rename_all = "lowercase")]
pub enum Origin {
    /// Installed from crates.io.
    Registry,
    /// Installed from an alternate registry.
    #[serde(rename = "other_registry")]
    OtherRegistry,
    /// Installed from a git repository
    Git {
        git_url: String,
        git_hash: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        git_reference: Option<GitReference>,
    },
    /// Installed from a local path (cargo install --path)
    Path { local_path: PathBuf },
}

/// Selector recorded by Cargo separately from the installed commit.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum GitReference {
    Branch(String),
    Tag(String),
    Rev(String),
}

impl GitReference {
    fn comparison_ref(&self) -> String {
        match self {
            Self::Branch(branch) => format!("refs/heads/{branch}"),
            Self::Tag(tag) => format!("refs/tags/{tag}"),
            Self::Rev(rev) => rev.clone(),
        }
    }

    fn install_args(&self) -> (&'static str, &str) {
        match self {
            Self::Branch(branch) => ("--branch", branch),
            Self::Tag(tag) => ("--tag", tag),
            Self::Rev(rev) => ("--rev", rev),
        }
    }
}

impl std::fmt::Display for Origin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Origin::Registry => write!(f, "crates.io"),
            Origin::OtherRegistry => write!(f, "alternate registry"),
            Origin::Git { .. } => write!(f, "git"),
            Origin::Path { .. } => write!(f, "path"),
        }
    }
}

/// A globally installed cargo crate
#[derive(Debug, Clone, Serialize)]
pub struct GlobalPackage {
    pub name: String,
    pub installed_version: Option<Version>,
    #[serde(flatten)]
    pub origin: Origin,
    pub binaries: Vec<String>,
}

pub type GlobalCheck = check_updates_core::global::GlobalCheck<GlobalPackage>;

/// Discovers globally installed Cargo crates from the install root.
#[derive(Default)]
pub struct GlobalPackageDiscovery {}

impl GlobalPackageDiscovery {
    pub fn new() -> Self {
        Self {}
    }

    /// Read the install root's .crates.toml and return discovered packages.
    pub fn discover(&self) -> Result<Vec<GlobalPackage>> {
        self.discover_in_root(&crate::cargo_home::install_root()?)
    }

    fn discover_in_root(&self, root: &Path) -> Result<Vec<GlobalPackage>> {
        let path = root.join(".crates.toml");
        match std::fs::read_to_string(&path) {
            Ok(contents) => self
                .parse_crates_toml(&contents)
                .with_context(|| format!("could not parse {}", path.display())),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error).with_context(|| format!("could not read {}", path.display())),
        }
    }

    /// Parse the contents of .crates.toml
    ///
    /// Format:
    /// ```toml
    /// [v1]
    /// "bat 0.26.1 (registry+https://github.com/rust-lang/crates.io-index)" = ["bat"]
    /// "rtk 0.35.0 (git+https://github.com/rtk-ai/rtk#8a7106c8...)" = ["rtk"]
    /// "brokkr 0.1.0 (path+file:///home/folk/Programs/brokkr)" = ["brokkr"]
    /// ```
    fn parse_crates_toml(&self, contents: &str) -> Result<Vec<GlobalPackage>> {
        let parsed: toml::Value = toml::from_str(contents)?;
        let mut packages = Vec::new();

        let v1 = parsed
            .get("v1")
            .and_then(toml::Value::as_table)
            .context("missing or invalid [v1] install table")?;

        for (key, value) in v1 {
            let binaries: Vec<String> = value
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();

            if let Some(pkg) = self.parse_crate_key(key, binaries) {
                packages.push(pkg);
            }
        }

        Ok(packages)
    }

    /// Parse a single crate key like:
    /// "bat 0.26.1 (registry+https://github.com/rust-lang/crates.io-index)"
    /// "rtk 0.35.0 (git+https://github.com/rtk-ai/rtk#8a7106c8f2996ebc75b38a71c5f342f17811ce39)"
    /// "brokkr 0.1.0 (path+file:///home/folk/Programs/brokkr)"
    fn parse_crate_key(&self, key: &str, binaries: Vec<String>) -> Option<GlobalPackage> {
        // Split: "name version (source)"
        let paren_start = key.find('(')?;
        let paren_end = key.rfind(')')?;
        let source_str = key.get(paren_start + 1..paren_end)?;
        let name_version = key[..paren_start].trim();

        // Split name and version
        let space_idx = name_version.rfind(' ')?;
        let name = &name_version[..space_idx];
        let version_str = &name_version[space_idx + 1..];

        // The package identity and source are usable even when its version is unreadable.
        let installed_version = Version::from_str(version_str).ok();

        let source = CargoSource::from_record(Some(source_str));
        let origin = if source == CargoSource::CratesIo {
            Origin::Registry
        } else if source.is_registry() {
            Origin::OtherRegistry
        } else if source == CargoSource::Git {
            let git_part = source_str.strip_prefix("git+")?;
            // PackageId uses Cargo's unencoded source URL display. Split the
            // selector from the precise commit while preserving literal ref characters.
            let (source, git_hash) = match git_part.rsplit_once('#') {
                Some((source, hash)) => (source, Some(hash.to_string())),
                None => (git_part, None),
            };
            let (git_url, git_reference) = source
                .split_once('?')
                .and_then(|(url, query)| {
                    let (key, value) = query.split_once('=')?;
                    let reference = match key {
                        "branch" | "ref" => GitReference::Branch(value.to_string()),
                        "tag" => GitReference::Tag(value.to_string()),
                        "rev" => GitReference::Rev(value.to_string()),
                        _ => return None,
                    };
                    Some((url, Some(reference)))
                })
                .unwrap_or((source, None));
            Origin::Git {
                git_url: git_url.to_string(),
                git_hash,
                git_reference,
            }
        } else {
            let path = source_str.strip_prefix("path+")?;
            let local_path = if path.starts_with("file://") {
                Url::parse(path).ok()?.to_file_path().ok()?
            } else {
                PathBuf::from(path)
            };
            // Worktree discovery belongs to the check so failures still get a row.
            Origin::Path { local_path }
        };

        Some(GlobalPackage {
            name: name.to_string(),
            installed_version,
            origin,
            binaries,
        })
    }
}

/// How many GitHub API requests we allow in flight at once.
const GIT_CHECK_CONCURRENCY: usize = 5;

/// Check git repositories for newer commits
///
/// Requests run concurrently under a semaphore instead of in a sequential
/// `for` loop of awaits. `progress` is invoked once per completed
/// package with a monotonically increasing count.
pub async fn check_git_updates<F>(
    packages: &[GlobalPackage],
    progress: F,
) -> HashMap<String, Verdict>
where
    F: Fn(usize) + Send + Sync + 'static,
{
    check_git_updates_with_failures(packages, progress).await.0
}

/// Check GitHub installs and retain classified failures for error reporting.
pub async fn check_git_updates_with_failures<F>(
    packages: &[GlobalPackage],
    progress: F,
) -> (HashMap<String, Verdict>, Vec<FetchError>)
where
    F: Fn(usize) + Send + Sync + 'static,
{
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let client = FetchClient::github();

    let semaphore = Arc::new(tokio::sync::Semaphore::new(GIT_CHECK_CONCURRENCY));
    let done = Arc::new(AtomicUsize::new(0));
    let progress = Arc::new(progress);

    let mut tasks = tokio::task::JoinSet::new();
    let mut task_names = HashMap::new();

    for pkg in packages {
        let Origin::Git {
            git_url,
            git_hash,
            git_reference,
        } = &pkg.origin
        else {
            continue;
        };
        let url = git_url.clone();
        let installed_hash = git_hash.clone();
        let reference = git_reference
            .as_ref()
            .map_or_else(|| "HEAD".to_string(), GitReference::comparison_ref);

        let name = pkg.name.clone();
        let task_name = name.clone();
        let client = client.clone();
        let semaphore = Arc::clone(&semaphore);
        let done = Arc::clone(&done);
        let progress = Arc::clone(&progress);

        let task = tasks.spawn(async move {
            let _permit = semaphore.acquire().await;

            let status = match installed_hash {
                None => Ok(Verdict::NotChecked {
                    reason: "installed commit unavailable",
                }),
                Some(hash) => match github_comparison_url(&url, &hash, &reference) {
                    Some(url) => check_github_repo(&client, &name, url.as_str(), &hash).await,
                    None => Ok(Verdict::NotChecked {
                        reason: "unsupported git remote",
                    }),
                },
            };

            (*progress)(done.fetch_add(1, Ordering::Relaxed) + 1);
            status
        });
        task_names.insert(task.id(), task_name);
    }

    let mut results = HashMap::new();
    let mut failures = Vec::new();
    while let Some(joined) = tasks.join_next_with_id().await {
        let id = match &joined {
            Ok((id, _)) => *id,
            Err(error) => error.id(),
        };
        let name = task_names.remove(&id).expect("GitHub task has a package");
        let status = match joined {
            Ok((_, status)) => status,
            Err(error) => Err(FetchError::new(
                &name,
                FetchErrorKind::TaskFailed,
                format!("GitHub comparison task for '{name}' failed: {error}"),
            )),
        };
        let verdict = match status {
            Ok(verdict) => verdict,
            Err(error) => {
                let verdict = github_failure_verdict(error.kind);
                failures.push(error);
                verdict
            }
        };
        results.insert(name, verdict);
    }

    (results, failures)
}

/// Extract owner/repo from a GitHub URL
///
/// Only github.com is accepted. The previous implementation took the last two
/// `/`-separated segments of any URL, so gitlab/codeberg/gitea/sourcehut
/// remotes were happily sent to api.github.com.
fn parse_github_url(url: &str) -> Option<(String, String)> {
    let url = url.trim().trim_end_matches('/');
    let url = url.strip_suffix(".git").unwrap_or(url);

    // scp-like form: git@github.com:owner/repo
    let rest = if let Some(rest) = url.strip_prefix("git@github.com:") {
        rest
    } else {
        // URL form, with or without scheme and with or without a leading www.
        let without_scheme = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"))
            .or_else(|| url.strip_prefix("ssh://git@"))
            .or_else(|| url.strip_prefix("git://"))
            .unwrap_or(url);
        let without_www = without_scheme
            .strip_prefix("www.")
            .unwrap_or(without_scheme);
        without_www.strip_prefix("github.com/")?
    };

    let mut parts = rest.split('/').filter(|s| !s.is_empty());
    let owner = parts.next()?;
    let repo = parts.next()?;
    // Anything deeper than owner/repo is not a repository root.
    if parts.next().is_some() {
        return None;
    }
    Some((owner.to_string(), repo.to_string()))
}

fn github_comparison_url(remote: &str, installed: &str, reference: &str) -> Option<Url> {
    if remote.contains(['?', '#']) {
        return None;
    }
    let (owner, repo) = parse_github_url(remote)?;
    let mut url = Url::parse("https://api.github.com").ok()?;
    let comparison = format!("{installed}...{reference}");
    url.path_segments_mut()
        .ok()?
        .extend(["repos", &owner, &repo, "compare", &comparison]);
    Some(url)
}

fn github_failure_verdict(kind: FetchErrorKind) -> Verdict {
    // Verdict stores a static reason. The batch also retains the typed error
    // and its details for callers that build a separate error list.
    Verdict::unknown(match kind {
        FetchErrorKind::NotFound => "GitHub repository or comparison ref unavailable (404)",
        FetchErrorKind::RateLimited => "GitHub API rate limit exceeded",
        FetchErrorKind::ServerError => "GitHub API server error",
        FetchErrorKind::HttpStatus => "GitHub comparison returned an HTTP error",
        FetchErrorKind::Timeout => "GitHub comparison timed out",
        FetchErrorKind::Network => "GitHub comparison network or HTTP client failure",
        FetchErrorKind::Parse => "invalid GitHub comparison response",
        FetchErrorKind::TaskFailed => "GitHub comparison task failed",
        _ => "GitHub comparison failed",
    })
}

async fn check_github_repo(
    client: &FetchClient,
    package: &str,
    url: &str,
    installed_hash: &str,
) -> Result<Verdict, FetchError> {
    let transport_error = |error: reqwest::Error| {
        FetchError::new(
            package,
            classify_transport(&error),
            format!("GitHub comparison: {}", error.without_url()),
        )
    };
    let response = client
        .get(package)?
        .get(url)
        .send()
        .await
        .map_err(transport_error)?;

    let status = response.status();
    if !status.is_success() {
        let mut kind = classify_status(status, &[reqwest::StatusCode::NOT_FOUND]);
        if status == reqwest::StatusCode::FORBIDDEN {
            let headers = response.headers();
            let limit_header = headers.contains_key(reqwest::header::RETRY_AFTER)
                || headers
                    .get("x-ratelimit-remaining")
                    .is_some_and(|remaining| remaining.as_bytes() == b"0");
            if limit_header
                || response
                    .json::<serde_json::Value>()
                    .await
                    .ok()
                    .and_then(|body| body.get("message")?.as_str().map(str::to_ascii_lowercase))
                    .is_some_and(|message| message.contains("rate limit"))
            {
                kind = FetchErrorKind::RateLimited;
            }
        }
        return Err(FetchError::new(
            package,
            kind,
            format!("GitHub comparison returned HTTP {status}"),
        ));
    }

    let json = response.json().await.map_err(transport_error)?;
    github_comparison_verdict(&json, installed_hash).ok_or_else(|| {
        FetchError::new(
            package,
            FetchErrorKind::Parse,
            "Missing or inconsistent GitHub comparison status or ahead_by count",
        )
    })
}

fn github_comparison_verdict(json: &serde_json::Value, installed_hash: &str) -> Option<Verdict> {
    let status = json.get("status")?.as_str()?;
    // ahead_by counts commits only the comparison target has.
    let ahead_by = json.get("ahead_by")?.as_u64()?;

    match (status, ahead_by) {
        ("ahead" | "diverged", 1..) => {
            // GitHub documents that the last commit in the unpaginated
            // comparison is the newest, including when it caps the list.
            let latest_hash = json
                .get("commits")
                .and_then(serde_json::Value::as_array)
                .and_then(|commits| commits.last())
                .and_then(|commit| commit.get("sha"))
                .and_then(serde_json::Value::as_str)
                .filter(|sha| !sha.is_empty())
                .map(str::to_string);
            Some(Verdict::source(ahead_by, latest_hash, false))
        }
        ("identical", 0) => Some(Verdict::source(0, Some(installed_hash.to_string()), false)),
        ("behind", 0) => Some(Verdict::source(0, None, false)),
        _ => None,
    }
}

/// Check path installs once per Git worktree while keeping the member path for reinstalling.
pub async fn check_path_updates(packages: &[GlobalPackage]) -> HashMap<String, Verdict> {
    let paths: Vec<_> = packages
        .iter()
        .filter_map(|pkg| match &pkg.origin {
            Origin::Path { local_path } => Some((pkg.name.clone(), local_path.clone())),
            _ => None,
        })
        .collect();
    let (worktrees, mut results) =
        match tokio::task::spawn_blocking(move || group_worktrees(paths)).await {
            Ok(grouped) => grouped,
            Err(_) => {
                return packages
                    .iter()
                    .filter(|pkg| matches!(pkg.origin, Origin::Path { .. }))
                    .map(|pkg| {
                        (
                            pkg.name.clone(),
                            Verdict::unknown("Git worktree discovery task failed"),
                        )
                    })
                    .collect();
            }
        };

    let mut tasks = tokio::task::JoinSet::new();
    let mut task_names = HashMap::new();
    for (root, names) in worktrees {
        let task = tasks.spawn_blocking(move || check_local_git_repo(&root));
        task_names.insert(task.id(), names);
    }
    while let Some(joined) = tasks.join_next_with_id().await {
        let (id, status) = match joined {
            Ok(result) => result,
            Err(error) => (
                error.id(),
                Verdict::unknown("Git worktree check task failed"),
            ),
        };
        let names = task_names.remove(&id).expect("worktree task has packages");
        results.extend(names.into_iter().map(|name| (name, status.clone())));
    }

    results
}

fn group_worktrees(
    paths: Vec<(String, PathBuf)>,
) -> (HashMap<PathBuf, Vec<String>>, HashMap<String, Verdict>) {
    let mut worktrees: HashMap<PathBuf, Vec<String>> = HashMap::new();
    let mut failed = HashMap::new();
    for (name, path) in paths {
        match git_worktree_root(&path) {
            Some(root) => worktrees.entry(root).or_default().push(name),
            None => {
                failed.insert(name, Verdict::unknown("could not find local Git worktree"));
            }
        }
    }
    (worktrees, failed)
}

fn git_worktree_root(path: &Path) -> Option<PathBuf> {
    let output = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(path)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let path = output.stdout.strip_suffix(b"\n")?;
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(path)))
    }
    #[cfg(not(unix))]
    {
        Some(PathBuf::from(std::str::from_utf8(path).ok()?))
    }
}

/// Use Git's transport timeouts and suppress Git's credential prompts.
fn git_fetch_command(path: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.args([
        "-c",
        "http.lowSpeedLimit=1000",
        "-c",
        "http.lowSpeedTime=15",
        "fetch",
        "--quiet",
    ]);
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.env("GIT_ASKPASS", "");
    cmd.current_dir(path);
    if std::env::var_os("GIT_SSH_COMMAND").is_none()
        && std::env::var_os("GIT_SSH").is_none()
        && Command::new("git")
            .args(["config", "--get", "core.sshCommand"])
            .current_dir(path)
            .output()
            .is_ok_and(|output| output.status.code() == Some(1))
    {
        cmd.env(
            "GIT_SSH_COMMAND",
            "ssh -o BatchMode=yes -o ConnectTimeout=10",
        );
    }
    cmd
}

// The comparison succeeded, but Cargo cannot establish the installed binary's commit.
pub const PATH_INSTALLED_COMMIT_UNKNOWN: &str =
    "Cargo does not record the installed commit for path installs";

/// Check a local git repo for how far behind it is from its remote.
fn check_local_git_repo(path: &Path) -> Verdict {
    let head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(path)
        .output();
    if !head.is_ok_and(|output| output.status.success()) {
        return Verdict::unknown("could not read local HEAD");
    }

    let status = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(path)
        .output();
    let Ok(status) = status else {
        return Verdict::unknown("git status could not run");
    };
    let Some(dirty) = worktree_dirty(&status) else {
        return Verdict::unknown("git status failed");
    };

    if !git_fetch_command(path)
        .output()
        .is_ok_and(|output| output.status.success())
    {
        return Verdict::Unknown {
            reason: "git fetch failed",
            dirty: Some(dirty),
        };
    }

    let commits_behind = Command::new("git")
        .args(["rev-list", "--count", "HEAD..@{upstream}"])
        .current_dir(path)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8_lossy(&output.stdout).trim().parse().ok());

    match commits_behind {
        // Cargo's path install record has no commit. A checkout that has
        // caught up with upstream may still have an older binary installed.
        Some(0) => Verdict::Unknown {
            reason: PATH_INSTALLED_COMMIT_UNKNOWN,
            dirty: Some(dirty),
        },
        Some(count) => Verdict::source(count, None, dirty),
        None => Verdict::Unknown {
            reason: "could not count commits behind upstream",
            dirty: Some(dirty),
        },
    }
}

fn worktree_dirty(status: &std::process::Output) -> Option<bool> {
    status.status.success().then_some(!status.stdout.is_empty())
}

/// Generate terminal suggestions for global crates whose verdict allows an upgrade.
pub fn generate_upgrade_commands(checks: &[GlobalCheck]) -> Vec<UpgradeCommand> {
    let mut commands = Vec::new();
    let mut install_root = None;

    for check in checks.iter().filter(|check| check.verdict.can_upgrade()) {
        let name = check.package.name.as_str();
        let command = match (&check.package.origin, &check.verdict) {
            (Origin::Registry, Verdict::Outdated { target, .. }) => {
                UpgradeCommand::Command(CommandLine::new(
                    "cargo",
                    ["install", "--version", target.original.as_str(), "--", name],
                ))
            }
            (
                Origin::Git {
                    git_url,
                    git_reference,
                    ..
                },
                Verdict::SourceDrift { .. },
            ) => {
                // Cargo defaults to the crate's default features on install. Discovery
                // reads .crates.toml, which only gives us the package and binary names.
                commands.push(UpgradeCommand::Comment(format!(
                    "If {name} was installed with custom features, pass the original feature flags."
                )));
                let mut args = vec!["install", "--git", git_url.as_str()];
                if let Some(reference) = git_reference {
                    let (flag, value) = reference.install_args();
                    args.extend([flag, value]);
                }
                // Leaving the selector implicit keeps default-branch installs tracking HEAD.
                args.extend(["--", name]);
                UpgradeCommand::Command(CommandLine::new("cargo", args))
            }
            (
                Origin::Path { local_path },
                Verdict::SourceDrift {
                    commits_behind,
                    dirty,
                    ..
                },
            ) => {
                match (*dirty, *commits_behind, local_path.to_str()) {
                    // A local edit is source drift, but rebuilding it is not an upgrade.
                    (_, 0, _) => continue,
                    (true, n, _) => UpgradeCommand::Comment(format!(
                        "{name} is {n} commit(s) behind with uncommitted changes in {}. Commit or stash them before upgrading.",
                        local_path.to_string_lossy().escape_debug()
                    )),
                    (false, _, Some(path)) => {
                        let root = install_root.get_or_insert_with(crate::cargo_home::install_root);
                        let Some(root) = root.as_ref().ok().and_then(|root| root.to_str()) else {
                            commands.push(UpgradeCommand::Comment(format!(
                                "Pull and reinstall {name} from its checkout using the original Cargo install root."
                            )));
                            continue;
                        };
                        UpgradeCommand::Command(
                            CommandLine::new("git", ["-C", path, "pull", "--ff-only"]).then(
                                "cargo",
                                ["install", "--root", root, "--path", path, "--", name],
                            ),
                        )
                    }
                    (false, _, None) => UpgradeCommand::Comment(format!(
                        "Pull and reinstall {name} from its checkout. The path cannot be rendered as UTF-8."
                    )),
                }
            }
            _ => continue,
        };
        commands.push(command);
    }

    commands
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn discovery_distinguishes_missing_and_unreadable_tracking_files() -> Result<()> {
        let temp = tempfile::TempDir::new_in(env!("CARGO_MANIFEST_DIR"))?;
        let discovery = GlobalPackageDiscovery::new();
        assert!(discovery.discover_in_root(temp.path())?.is_empty());
        std::fs::create_dir(temp.path().join(".crates.toml"))?;
        let error = discovery
            .discover_in_root(temp.path())
            .expect_err("unreadable tracking file");
        assert!(error.to_string().contains("could not read"));
        Ok(())
    }

    #[test]
    fn test_parse_crate_key_registry() {
        let discovery = GlobalPackageDiscovery::new();
        let key = "bat 0.26.1 (registry+https://github.com/rust-lang/crates.io-index)";
        let pkg = discovery
            .parse_crate_key(key, vec!["bat".to_string()])
            .unwrap();
        assert_eq!(pkg.name, "bat");
        assert_eq!(
            pkg.installed_version.as_ref().unwrap().to_string(),
            "0.26.1"
        );
        assert_eq!(pkg.origin, Origin::Registry);
    }

    #[test]
    fn test_parse_crate_key_git() {
        let discovery = GlobalPackageDiscovery::new();
        let key = "rtk 0.35.0 (git+https://github.com/rtk-ai/rtk#8a7106c8f2996ebc75b38a71c5f342f17811ce39)";
        let pkg = discovery
            .parse_crate_key(key, vec!["rtk".to_string()])
            .unwrap();
        assert_eq!(pkg.name, "rtk");
        assert_eq!(
            pkg.installed_version.as_ref().unwrap().to_string(),
            "0.35.0"
        );
        let Origin::Git {
            git_url,
            git_hash,
            git_reference,
        } = pkg.origin
        else {
            panic!("expected git origin");
        };
        assert_eq!(git_url, "https://github.com/rtk-ai/rtk");
        assert_eq!(git_reference, None);
        assert_eq!(
            git_hash.as_deref(),
            Some("8a7106c8f2996ebc75b38a71c5f342f17811ce39")
        );
    }

    #[test]
    fn git_install_selectors_keep_their_ref_and_reinstall_flag() {
        for (query, reference, target, flag, value) in [
            (
                "branch=release/1+hotfix",
                GitReference::Branch("release/1+hotfix".into()),
                "refs%2Fheads%2Frelease%2F1+hotfix",
                "--branch",
                "release/1+hotfix",
            ),
            (
                "tag=v1.2.3",
                GitReference::Tag("v1.2.3".into()),
                "refs%2Ftags%2Fv1.2.3",
                "--tag",
                "v1.2.3",
            ),
            (
                "rev=refs/pull/17/head",
                GitReference::Rev("refs/pull/17/head".into()),
                "refs%2Fpull%2F17%2Fhead",
                "--rev",
                "refs/pull/17/head",
            ),
        ] {
            let key = format!("example 1.0.0 (git+https://github.com/owner/repo.git?{query}#abc)");
            let package = GlobalPackageDiscovery::new()
                .parse_crate_key(&key, Vec::new())
                .expect("Git install");
            let Origin::Git {
                git_url,
                git_hash,
                git_reference,
            } = &package.origin
            else {
                panic!("expected Git origin");
            };
            assert_eq!(git_reference.as_ref(), Some(&reference));
            assert_eq!(git_hash.as_deref(), Some("abc"));
            let url = github_comparison_url(git_url, "abc", &reference.comparison_ref())
                .expect("GitHub comparison URL");
            assert_eq!(
                url.path(),
                format!("/repos/owner/repo/compare/abc...{target}")
            );

            let commands = generate_upgrade_commands(&[GlobalCheck {
                package,
                verdict: Verdict::source(1, None, false),
            }]);
            assert_eq!(
                commands[1].to_string(),
                format!(
                    "cargo install --git https://github.com/owner/repo.git {flag} {value} -- example"
                )
            );
        }
    }

    #[test]
    fn encoded_workspace_member_keeps_its_install_path() -> Result<()> {
        let temp = tempfile::TempDir::new_in(env!("CARGO_MANIFEST_DIR"))?;
        let init = Command::new("git")
            .arg("init")
            .current_dir(temp.path())
            .output()?;
        assert!(init.status.success());
        let member = temp.path().join("member with spaces");
        std::fs::create_dir(&member)?;
        let url = Url::from_file_path(&member)
            .map_err(|()| anyhow::anyhow!("member path is not absolute"))?;
        assert!(url.as_str().contains("%20"));
        let key = format!("example 1.0.0 (path+{url})");
        let package = GlobalPackageDiscovery::new()
            .parse_crate_key(&key, Vec::new())
            .expect("workspace member");
        assert_eq!(
            package.origin,
            Origin::Path {
                local_path: member.clone()
            }
        );

        let (worktrees, failures) = group_worktrees(vec![
            (package.name, member),
            ("another".into(), temp.path().to_path_buf()),
        ]);
        assert!(failures.is_empty());
        assert_eq!(worktrees.len(), 1);
        let (root, names) = worktrees.into_iter().next().expect("shared checkout");
        assert_eq!(root.canonicalize()?, temp.path().canonicalize()?);
        assert_eq!(names, ["example", "another"]);
        Ok(())
    }

    #[test]
    fn test_parse_crate_key_path_no_git() {
        let discovery = GlobalPackageDiscovery::new();
        let temp = tempfile::tempdir_in(".").unwrap();
        let absent = temp.path().canonicalize().unwrap().join("missing");
        let url = Url::from_file_path(&absent).unwrap();
        let key = format!("fakecrate 0.1.0 (path+{url})");
        let pkg = discovery
            .parse_crate_key(&key, vec!["fakecrate".to_string()])
            .unwrap();
        assert_eq!(
            pkg.origin,
            Origin::Path {
                local_path: absent.clone()
            }
        );

        let (worktrees, failures) = group_worktrees(vec![(pkg.name.clone(), absent)]);
        assert!(worktrees.is_empty());
        assert_eq!(
            failures[&pkg.name].reason(),
            Some("could not find local Git worktree")
        );
    }

    #[test]
    fn test_parse_crate_key_path_with_git() {
        let discovery = GlobalPackageDiscovery::new();
        // Use this repo itself as a known git repo
        let this_repo = env!("CARGO_MANIFEST_DIR");
        let parent = std::path::Path::new(this_repo).parent().unwrap();
        let key = format!("testrepo 0.1.0 (path+file://{})", parent.display());
        let pkg = discovery.parse_crate_key(&key, vec!["testrepo".to_string()]);
        assert!(pkg.is_some());
        let pkg = pkg.unwrap();
        assert_eq!(
            pkg.origin,
            Origin::Path {
                local_path: parent.to_path_buf()
            }
        );
    }

    #[test]
    fn test_parse_crates_toml() {
        let discovery = GlobalPackageDiscovery::new();
        let toml = r#"[v1]
"bat unknown (registry+https://github.com/rust-lang/crates.io-index)" = ["bat"]
"rtk 0.35.0 (git+https://github.com/rtk-ai/rtk#8a7106c8f2996ebc75b38a71c5f342f17811ce39)" = ["rtk"]
"fakecrate 0.1.0 (path+file:///nonexistent/fakecrate)" = ["fakecrate"]
"#;
        let packages = discovery.parse_crates_toml(toml).unwrap();
        assert_eq!(packages.len(), 3);

        let registry = packages.iter().find(|p| p.name == "bat").unwrap();
        assert_eq!(registry.origin, Origin::Registry);
        assert!(registry.installed_version.is_none());

        let git = packages.iter().find(|p| p.name == "rtk").unwrap();
        assert!(matches!(git.origin, Origin::Git { .. }));
    }

    #[test]
    fn crates_toml_requires_v1_table() {
        let discovery = GlobalPackageDiscovery::new();
        assert!(discovery.parse_crates_toml("[v2]\n").is_err());
        assert!(discovery.parse_crates_toml("v1 = []").is_err());
        assert!(discovery.parse_crates_toml("[v1]\n").unwrap().is_empty());
    }

    #[test]
    fn test_parse_github_url() {
        let (owner, repo) = parse_github_url("https://github.com/rtk-ai/rtk").unwrap();
        assert_eq!(owner, "rtk-ai");
        assert_eq!(repo, "rtk");

        let (owner, repo) = parse_github_url("https://github.com/wild-linker/wild.git").unwrap();
        assert_eq!(owner, "wild-linker");
        assert_eq!(repo, "wild");

        let (owner, repo) = parse_github_url("git@github.com:rtk-ai/rtk.git").unwrap();
        assert_eq!(owner, "rtk-ai");
        assert_eq!(repo, "rtk");

        let (owner, repo) = parse_github_url("ssh://git@github.com/rtk-ai/rtk").unwrap();
        assert_eq!(owner, "rtk-ai");
        assert_eq!(repo, "rtk");
    }

    #[test]
    fn test_parse_github_url_rejects_other_forges() {
        assert!(parse_github_url("https://gitlab.com/owner/repo").is_none());
        assert!(parse_github_url("https://codeberg.org/owner/repo").is_none());
        assert!(parse_github_url("https://git.sr.ht/~user/repo").is_none());
        assert!(parse_github_url("https://git.example.com/owner/repo").is_none());
        assert!(parse_github_url("git@gitlab.com:owner/repo.git").is_none());
        // github.io pages and deeper paths are not repository roots
        assert!(parse_github_url("https://owner.github.io/repo").is_none());
        assert!(parse_github_url("https://github.com/owner/repo/tree/main").is_none());
    }

    fn path_check(verdict: Verdict) -> GlobalCheck {
        GlobalCheck {
            package: GlobalPackage {
                name: "local".to_string(),
                installed_version: Some("0.1.0".parse().unwrap()),
                origin: Origin::Path {
                    local_path: PathBuf::from("/p"),
                },
                binaries: vec!["local".to_string()],
            },
            verdict,
        }
    }

    #[tokio::test]
    async fn panicked_github_worker_keeps_its_package() {
        let mut package = path_check(Verdict::unknown("unused")).package;
        package.origin = Origin::Git {
            git_url: "https://github.com/owner/repo".to_string(),
            git_hash: None,
            git_reference: None,
        };
        let name = package.name.clone();
        let (verdicts, failures) = check_git_updates_with_failures(&[package], |_| {
            panic!("progress callback failed");
        })
        .await;

        assert_eq!(
            verdicts[&name].reason(),
            Some("GitHub comparison task failed")
        );
        assert!(matches!(
            failures.as_slice(),
            [failure] if failure.package == name && failure.kind == FetchErrorKind::TaskFailed
        ));
    }

    #[test]
    fn diverged_github_comparison_reports_upstream_commits() {
        let head = "bb8254426dc8cf8e3a46f281865ce6e3c7c81c6d";
        let response = serde_json::json!({
            "status": "diverged",
            "ahead_by": 729,
            "behind_by": 59,
            "commits": [{"sha": head}],
        });
        let verdict = github_comparison_verdict(&response, "installed").unwrap();
        assert!(matches!(
            verdict,
            Verdict::SourceDrift { commits_behind: 729, latest_hash: Some(hash), .. }
                if hash == head
        ));
    }

    #[tokio::test]
    async fn github_failures_keep_their_kind_and_serialize_as_unknown() {
        use wiremock::matchers::path;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let client = FetchClient::github();
        let cases = [
            (
                ResponseTemplate::new(404),
                FetchErrorKind::NotFound,
                "GitHub repository or comparison ref unavailable (404)",
            ),
            (
                ResponseTemplate::new(403).insert_header("x-ratelimit-remaining", "0"),
                FetchErrorKind::RateLimited,
                "GitHub API rate limit exceeded",
            ),
            (
                ResponseTemplate::new(403),
                FetchErrorKind::HttpStatus,
                "GitHub comparison returned an HTTP error",
            ),
            (
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "status": "unrecognized",
                    "ahead_by": 0,
                })),
                FetchErrorKind::Parse,
                "invalid GitHub comparison response",
            ),
        ];

        for (index, (response, kind, reason)) in cases.into_iter().enumerate() {
            let endpoint = format!("/compare/{index}");
            Mock::given(path(endpoint.as_str()))
                .respond_with(response)
                .mount(&server)
                .await;
            let url = format!("{}{endpoint}", server.uri());
            let error = check_github_repo(&client, "example", &url, "installed")
                .await
                .unwrap_err();
            assert_eq!(error.package, "example");
            assert_eq!(error.kind, kind);

            let mut check = path_check(github_failure_verdict(error.kind));
            check.package.origin = Origin::Git {
                git_url: "https://github.com/owner/repo".to_string(),
                git_hash: Some("installed".to_string()),
                git_reference: None,
            };
            let json = serde_json::to_value(check).unwrap();
            assert_eq!(json["verdict"]["status"], "unknown");
            assert_eq!(json["verdict"]["reason"], reason);
            assert!(json["commits_behind"].is_null());
            assert!(json["latest_hash"].is_null());
        }
    }

    #[test]
    fn test_upgrade_command_clean_path_repo_pulls() {
        let mut check = path_check(Verdict::source(3, None, false));
        check.package.origin = Origin::Path {
            local_path: PathBuf::from("/path with spaces"),
        };
        let commands = generate_upgrade_commands(&[check]);
        assert_eq!(commands.len(), 1);
        let root = crate::cargo_home::install_root().expect("Cargo install root");
        let expected = CommandLine::new("git", ["-C", "/path with spaces", "pull", "--ff-only"])
            .then(
                "cargo",
                [
                    "install",
                    "--root",
                    root.to_str().expect("UTF-8 root"),
                    "--path",
                    "/path with spaces",
                    "--",
                    "local",
                ],
            );
        assert_eq!(commands, vec![UpgradeCommand::Command(expected)]);
    }

    #[test]
    fn test_upgrade_command_dirty_but_current_path_repo_is_omitted() {
        let commands = generate_upgrade_commands(&[path_check(Verdict::source(0, None, true))]);
        assert!(commands.is_empty());
    }

    #[test]
    fn test_upgrade_command_dirty_and_behind_path_repo_does_not_pull() {
        let commands = generate_upgrade_commands(&[path_check(Verdict::source(3, None, true))]);
        assert!(matches!(
            commands.as_slice(),
            [UpgradeCommand::Comment(message)] if message.contains("Commit or stash")
        ));
    }

    #[test]
    fn test_upgrade_commands_skip_failed_checks() {
        let check = path_check(Verdict::unknown("git status failed"));
        assert!(check.verdict.needs_attention());
        assert!(generate_upgrade_commands(&[check]).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn failed_git_status_cannot_report_a_clean_worktree() {
        use std::os::unix::process::ExitStatusExt;
        use std::process::{ExitStatus, Output};

        let mut output = Output {
            status: ExitStatus::from_raw(1 << 8),
            stdout: Vec::new(),
            stderr: b"fatal: could not read index".to_vec(),
        };
        assert_eq!(worktree_dirty(&output), None);
        output.status = ExitStatus::from_raw(0);
        assert_eq!(worktree_dirty(&output), Some(false));
        output.stdout = b" M Cargo.toml\n".to_vec();
        assert_eq!(worktree_dirty(&output), Some(true));
    }

    #[test]
    fn unknown_worktree_serializes_without_clean_or_current_claims() {
        let check = path_check(Verdict::unknown("git status failed"));
        let json = serde_json::to_value(check).unwrap();

        assert_eq!(json["package"]["source"], "path");
        assert_eq!(json["package"]["local_path"], "/p");
        assert_eq!(json["verdict"]["status"], "unknown");
        assert_eq!(json["verdict"]["reason"], "git status failed");
        assert!(json["has_dirty_changes"].is_null());
        assert!(json["commits_behind"].is_null());
        assert_eq!(json["check_failed"], true);
    }

    #[test]
    fn test_generate_upgrade_commands() {
        let installed = "0.26.1".parse().unwrap();
        let latest = "0.27.0-rc.1".parse().unwrap();
        let checks = [
            GlobalCheck {
                verdict: Verdict::compare(&installed, &latest, &latest),
                package: GlobalPackage {
                    name: "bat".to_string(),
                    installed_version: Some(installed),
                    origin: Origin::Registry,
                    binaries: vec!["bat".to_string()],
                },
            },
            GlobalCheck {
                package: GlobalPackage {
                    name: "rtk".to_string(),
                    installed_version: Some("0.35.0".parse().unwrap()),
                    origin: Origin::Git {
                        git_url: "https://github.com/rtk-ai/rtk".to_string(),
                        git_hash: Some("abc123".to_string()),
                        git_reference: None,
                    },
                    binaries: vec!["rtk".to_string()],
                },
                verdict: Verdict::source(5, Some("def456".to_string()), false),
            },
        ];

        let commands = generate_upgrade_commands(&checks);
        assert_eq!(commands.len(), 3);
        assert_eq!(
            commands[0].to_string(),
            "cargo install --version 0.27.0-rc.1 -- bat"
        );
        assert!(matches!(&commands[1], UpgradeCommand::Comment(_)));
        assert_eq!(
            commands[2].to_string(),
            "cargo install --git https://github.com/rtk-ai/rtk -- rtk"
        );
    }
}
