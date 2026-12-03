//! Cargo.lock lookup: which version did *this* consumer's declaration lock to?
//!
//! Cargo.lock records every package with its dependency edges, so the question
//! is answered from the consuming package's own edges, never from "some
//! version of that crate somewhere in the lock". The rule is the one in
//! `reference/resolution-principles.md`: a version is `Locked` only when the
//! lock proves the edge and the crate's registry identity; anything else is
//! `Unknown` with a reason.
//!
//! What the lock cannot tell us is which *declaration* an edge belongs to: it
//! does not record dependency kind or target. A consumer that declares the
//! same crate in several tables and has several edges to it is therefore
//! unknown rather than disambiguated by requirement matching, which can pick
//! the edge another table locked.

use crate::registry::RegistryId;
use anyhow::{Context, Result};
use check_updates_core::{Installed, Version};
use std::fs;
use std::path::Path;
use std::str::FromStr;
use toml::Value;

/// crates.io sources as Cargo.lock writes them.
const CRATES_IO: [&str; 2] = [
    "registry+https://github.com/rust-lang/crates.io-index",
    "sparse+https://index.crates.io/",
];

#[derive(Debug, Clone)]
struct LockPackage {
    name: String,
    version: String,
    source: Option<String>,
    /// Raw edges: `name`, `name version` or `name version (source)`.
    dependencies: Vec<String>,
    /// A `[replace]` redirection recorded on the package.
    replaced: bool,
}

/// One consumer's request.
#[derive(Debug, Clone, Copy)]
pub struct LockRequest<'a> {
    /// `[package].name` of the manifest that declared the dependency.
    pub consumer: &'a str,
    /// Upstream crate name (what Cargo.lock edges name).
    pub crate_name: &'a str,
    /// The Cargo requirement as written.
    pub requirement: &'a str,
    /// The registry the declaration resolves from.
    pub expected: Expected<'a>,
    /// The workspace declares `[patch]`, which can redirect a declaration to
    /// any source - another registry included - so no edge can be dismissed
    /// as belonging to some other declaration.
    pub patched: bool,
}

/// A registry source (`registry+` or `sparse+`), as opposed to a path (no
/// source) or git package.
fn is_registry_source(source: Option<&str>) -> bool {
    source.is_some_and(|s| s.starts_with("registry+") || s.starts_with("sparse+"))
}

/// The source a locked package must come from to prove a declaration.
#[derive(Debug, Clone, Copy)]
pub enum Expected<'a> {
    CratesIo,
    Registry(&'a RegistryId),
}

impl Expected<'_> {
    fn matches(&self, source: Option<&str>) -> bool {
        match (self, source) {
            (_, None) => false,
            (Expected::CratesIo, Some(s)) => CRATES_IO.contains(&s),
            (Expected::Registry(id), Some(s)) => id.matches_lock_source(s),
        }
    }
}

/// A parsed Cargo.lock.
pub struct CargoLock {
    packages: Vec<LockPackage>,
    /// Set when a package record could not be read. A dropped record could be
    /// the one that makes an edge ambiguous, so nothing is certified.
    malformed: Option<String>,
}

impl CargoLock {
    pub fn parse(path: &Path) -> Result<Self> {
        let content = fs::read_to_string(path)
            .with_context(|| format!("Failed to read {}", path.display()))?;
        Self::parse_str(&content).with_context(|| format!("Failed to parse {}", path.display()))
    }

    fn parse_str(content: &str) -> Result<Self> {
        let parsed: Value = toml::from_str(content)?;
        let mut packages = Vec::new();
        let mut malformed = None;

        // Old lock files keep the root package in a `[root]` table.
        let root = parsed.get("root").into_iter();
        let listed = parsed
            .get("package")
            .and_then(Value::as_array)
            .into_iter()
            .flatten();
        for package in root.chain(listed) {
            let (Some(name), Some(version)) = (
                package.get("name").and_then(Value::as_str),
                package.get("version").and_then(Value::as_str),
            ) else {
                malformed =
                    Some("Cargo.lock has a package record without a name or version".to_string());
                continue;
            };
            let source = match package.get("source") {
                None => None,
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => {
                    malformed = Some(format!(
                        "Cargo.lock record for {name} has an unreadable source"
                    ));
                    continue;
                }
            };
            packages.push(LockPackage {
                name: name.to_string(),
                version: version.to_string(),
                source,
                dependencies: package
                    .get("dependencies")
                    .and_then(Value::as_array)
                    .map(|deps| {
                        deps.iter()
                            .map(|d| d.as_str().unwrap_or_default().to_string())
                            .collect()
                    })
                    .unwrap_or_default(),
                replaced: package.get("replace").is_some(),
            });
        }
        Ok(Self {
            packages,
            malformed,
        })
    }

    /// Resolve one consumer's declaration.
    pub fn installed(&self, request: &LockRequest<'_>) -> Installed {
        let unknown = |reason: String| Installed::Unknown(reason);
        if let Some(reason) = &self.malformed {
            return unknown(reason.clone());
        }

        // The consumer is a local package: no source.
        let consumers: Vec<&LockPackage> = self
            .packages
            .iter()
            .filter(|p| p.name == request.consumer && p.source.is_none())
            .collect();
        let consumer = match consumers.as_slice() {
            [one] => *one,
            [] => {
                return unknown(format!(
                    "Cargo.lock has no entry for package {}; run cargo build",
                    request.consumer
                ));
            }
            _ => {
                return unknown(format!(
                    "Cargo.lock has several local packages named {}",
                    request.consumer
                ));
            }
        };

        // Every edge of the consumer that names this crate.
        let mut targets: Vec<&LockPackage> = Vec::new();
        for edge in &consumer.dependencies {
            let Some(parsed) = Edge::parse(edge) else {
                if edge.split_whitespace().next() == Some(request.crate_name) || edge.is_empty() {
                    return unknown(format!("Cargo.lock edge {edge:?} could not be read"));
                }
                continue;
            };
            if parsed.name != request.crate_name {
                continue;
            }
            let matches: Vec<&LockPackage> =
                self.packages.iter().filter(|p| parsed.matches(p)).collect();
            match matches.as_slice() {
                [one] => targets.push(one),
                _ => {
                    return unknown(format!(
                        "Cargo.lock edge {edge:?} does not name exactly one package"
                    ));
                }
            }
        }

        if targets.is_empty() {
            return unknown(format!(
                "Cargo.lock has no {} edge for {}; run cargo build",
                request.crate_name, request.consumer
            ));
        }
        // Edges to the same name from another *registry* belong to other
        // declarations and do not make this one ambiguous. Path and git edges
        // stay: a [patch] can redirect this very declaration to one, so they
        // still count toward ambiguity.
        let all_targets = targets.len();
        targets.retain(|p| {
            request.patched
                || request.expected.matches(p.source.as_deref())
                || !is_registry_source(p.source.as_deref())
        });
        if targets.is_empty() {
            return unknown(format!(
                "Cargo.lock locks {} from a different source than the declaration names ({all_targets} edge(s))",
                request.crate_name
            ));
        }
        // Several edges to one crate means several declarations locked it - now
        // or before the manifest was last edited. The lock does not record which
        // edge belongs to which table, so none of them proves this one.
        if targets.len() > 1 {
            return unknown(format!(
                "{} has several Cargo.lock edges to {} and the lock does not record which declaration each belongs to",
                request.consumer, request.crate_name
            ));
        }

        let Ok(requirement) = semver::VersionReq::parse(request.requirement.trim()) else {
            return unknown(format!(
                "requirement {:?} could not be evaluated",
                request.requirement
            ));
        };
        let satisfying: Vec<&LockPackage> = targets
            .into_iter()
            .filter(|p| semver::Version::parse(&p.version).is_ok_and(|v| requirement.matches(&v)))
            .collect();
        let locked = match satisfying.as_slice() {
            [one] => *one,
            [] => {
                return unknown(
                    "Cargo.lock was written for a different requirement; run cargo update"
                        .to_string(),
                );
            }
            _ => {
                return unknown(format!(
                    "several locked versions of {} satisfy {:?}",
                    request.crate_name, request.requirement
                ));
            }
        };

        if locked.replaced {
            return unknown(format!("{} is redirected by [replace]", request.crate_name));
        }
        if !request.expected.matches(locked.source.as_deref()) {
            return unknown(format!(
                "{} is locked from a path, git or other source than the declared registry",
                request.crate_name
            ));
        }
        match Version::from_str(&locked.version) {
            Ok(version) => Installed::Locked(version),
            Err(_) => unknown(format!(
                "locked version {:?} could not be read",
                locked.version
            )),
        }
    }
}

/// A dependency edge: `name`, `name version` or `name version (source)`.
struct Edge<'a> {
    name: &'a str,
    version: Option<&'a str>,
    source: Option<&'a str>,
}

impl<'a> Edge<'a> {
    fn parse(edge: &'a str) -> Option<Self> {
        let mut parts = edge.splitn(3, ' ');
        let name = parts.next().filter(|n| !n.is_empty())?;
        let version = parts.next();
        let source = match parts.next() {
            Some(rest) => Some(rest.strip_prefix('(')?.strip_suffix(')')?),
            None => None,
        };
        Some(Self {
            name,
            version,
            source,
        })
    }

    fn matches(&self, package: &LockPackage) -> bool {
        package.name == self.name
            && self.version.is_none_or(|v| v == package.version)
            && self.source.is_none_or(|s| {
                package
                    .source
                    .as_deref()
                    .is_some_and(|p| strip_fragment(p) == strip_fragment(s))
            })
    }
}

/// Git sources carry the exact commit as a `#fragment` on the package but not
/// always on the edge. The query (branch, tag, rev) is kept: it is identity.
fn strip_fragment(source: &str) -> &str {
    source.split('#').next().unwrap_or(source)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const LOCK: &str = r#"
version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = ["serde", "syn 1.0.109", "syn 2.0.60", "local", "gitdep"]

[[package]]
name = "other"
version = "0.1.0"
dependencies = ["serde"]

[[package]]
name = "serde"
version = "1.0.200"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "syn"
version = "1.0.109"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "syn"
version = "2.0.60"
source = "sparse+https://index.crates.io/"

[[package]]
name = "local"
version = "0.3.0"

[[package]]
name = "gitdep"
version = "1.2.0"
source = "git+https://github.com/u/gitdep?branch=main#abc123"

[[package]]
name = "lonely"
version = "9.9.9"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#;

    fn request<'a>(
        consumer: &'a str,
        crate_name: &'a str,
        requirement: &'a str,
    ) -> LockRequest<'a> {
        LockRequest {
            consumer,
            crate_name,
            requirement,
            expected: Expected::CratesIo,
            patched: false,
        }
    }

    // With [patch] in play, an other-registry edge may be this declaration,
    // redirected, so it is not filtered away.
    #[test]
    fn a_patched_workspace_keeps_other_registry_edges_ambiguous() {
        let lock = CargoLock::parse_str(
            r#"
[[package]]
name = "app"
version = "0.1.0"
dependencies = [
 "foo 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)",
 "foo 2.0.0 (sparse+https://b.test/)",
]

[[package]]
name = "foo"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "foo"
version = "2.0.0"
source = "sparse+https://b.test/"
"#,
        )
        .unwrap();
        let mut req = request("app", "foo", ">=1");
        assert_eq!(lock.installed(&req), locked("1.0.0"));
        req.patched = true;
        assert!(matches!(lock.installed(&req), Installed::Unknown(_)));
    }

    // A private registry crate and a crates.io crate of one name: each
    // declaration proves only the edge from its own source.
    #[test]
    fn edges_are_filtered_by_the_declared_registry() {
        let lock = CargoLock::parse_str(
            r#"
[[package]]
name = "app"
version = "0.1.0"
dependencies = [
 "foo 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)",
 "foo 5.0.0 (sparse+https://private.test/index/)",
]

[[package]]
name = "foo"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "foo"
version = "5.0.0"
source = "sparse+https://private.test/index/"
"#,
        )
        .unwrap();
        assert_eq!(lock.installed(&request("app", "foo", "1")), locked("1.0.0"));

        let private = RegistryId::sparse("sparse+https://private.test/index").unwrap();
        let mut req = request("app", "foo", "5");
        req.expected = Expected::Registry(&private);
        assert_eq!(lock.installed(&req), locked("5.0.0"));

        let other = RegistryId::sparse("sparse+https://elsewhere.test/").unwrap();
        req.expected = Expected::Registry(&other);
        assert!(matches!(lock.installed(&req), Installed::Unknown(_)));
    }

    // A path edge (a [patch] may have redirected this declaration there)
    // keeps the declaration ambiguous instead of being filtered away.
    #[test]
    fn path_edges_still_count_toward_ambiguity() {
        let lock = CargoLock::parse_str(
            r#"
[[package]]
name = "app"
version = "0.1.0"
dependencies = ["foo 1.0.0", "foo 2.0.0"]

[[package]]
name = "foo"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "foo"
version = "2.0.0"
"#,
        )
        .unwrap();
        assert!(matches!(
            lock.installed(&request("app", "foo", ">=1")),
            Installed::Unknown(_)
        ));
    }

    fn lock() -> CargoLock {
        CargoLock::parse_str(LOCK).unwrap()
    }

    fn locked(v: &str) -> Installed {
        Installed::Locked(Version::from_str(v).unwrap())
    }

    #[test]
    fn a_consumers_own_edge_is_locked() {
        assert_eq!(
            lock().installed(&request("app", "serde", "1.0")),
            locked("1.0.200")
        );
    }

    // Two edges to one crate: one may belong to a declaration that was since
    // removed or edited, and the lock does not say which is which, so a
    // requirement match is not proof.
    #[test]
    fn several_edges_to_one_crate_are_unknown() {
        assert!(matches!(
            lock().installed(&request("app", "syn", "1")),
            Installed::Unknown(_)
        ));
        assert!(matches!(
            lock().installed(&request("app", "syn", "2")),
            Installed::Unknown(_)
        ));
    }

    // A record that cannot be read might be the one that made an edge
    // ambiguous, so nothing is certified.
    #[test]
    fn a_malformed_record_blocks_certification() {
        let lock = CargoLock::parse_str(
            r#"
[[package]]
name = "app"
version = "0.1.0"
dependencies = ["foo"]

[[package]]
name = "foo"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "foo"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#,
        )
        .unwrap();
        assert!(matches!(
            lock.installed(&request("app", "foo", "1")),
            Installed::Unknown(_)
        ));
    }

    // The old fallback reported the highest version anywhere in the lock.
    #[test]
    fn a_crate_the_consumer_never_locked_is_unknown() {
        assert!(matches!(
            lock().installed(&request("app", "lonely", "9")),
            Installed::Unknown(_)
        ));
        assert!(matches!(
            lock().installed(&request("nobody", "serde", "1")),
            Installed::Unknown(_)
        ));
    }

    #[test]
    fn a_stale_requirement_is_unknown() {
        assert!(matches!(
            lock().installed(&request("app", "serde", "2")),
            Installed::Unknown(_)
        ));
    }

    // Cargo semantics: `^1.0` does not admit a prerelease of a later minor.
    #[test]
    fn prereleases_follow_cargo_requirement_rules() {
        let lock = CargoLock::parse_str(
            r#"
[[package]]
name = "app"
version = "0.1.0"
dependencies = ["foo"]

[[package]]
name = "foo"
version = "1.1.0-alpha.1"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#,
        )
        .unwrap();
        assert!(matches!(
            lock.installed(&request("app", "foo", "1.0")),
            Installed::Unknown(_)
        ));
    }

    #[test]
    fn path_git_and_replaced_packages_are_not_crates_io_releases() {
        assert!(matches!(
            lock().installed(&request("app", "local", "0.3")),
            Installed::Unknown(_)
        ));
        assert!(matches!(
            lock().installed(&request("app", "gitdep", "1")),
            Installed::Unknown(_)
        ));

        let replaced = CargoLock::parse_str(
            r#"
[[package]]
name = "app"
version = "0.1.0"
dependencies = ["foo"]

[[package]]
name = "foo"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
replace = "foo 1.0.0 (git+https://example.com/foo#abc)"
"#,
        )
        .unwrap();
        assert!(matches!(
            replaced.installed(&request("app", "foo", "1")),
            Installed::Unknown(_)
        ));
    }

    // Legacy lock files: a `[root]` table and no top-level version.
    #[test]
    fn legacy_root_table_is_a_package() {
        let lock = CargoLock::parse_str(
            r#"
[root]
name = "app"
version = "0.1.0"
dependencies = ["serde 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)"]

[[package]]
name = "serde"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#,
        )
        .unwrap();
        assert_eq!(
            lock.installed(&request("app", "serde", "1")),
            locked("1.0.0")
        );
    }

    #[test]
    fn git_edges_match_without_the_commit_fragment() {
        let edge =
            Edge::parse("gitdep 1.2.0 (git+https://github.com/u/gitdep?branch=main)").unwrap();
        let lock = lock();
        let package = lock.packages.iter().find(|p| p.name == "gitdep").unwrap();
        assert!(edge.matches(package));
        let other_branch =
            Edge::parse("gitdep 1.2.0 (git+https://github.com/u/gitdep?branch=dev)").unwrap();
        assert!(!other_branch.matches(package));
    }
}
