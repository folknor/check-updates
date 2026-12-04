//! `package-lock.json` / `npm-shrinkwrap.json`.

use anyhow::{Context, Result};
use check_updates_core::installed::UnknownReason;
use serde::Deserialize;
use std::collections::HashMap;

use super::{
    DeclaredEdges, Evidence, NPM_PRECEDENCE, Origin, Request, Resolution, consumer_missing,
    edge_missing, judge,
};

/// v2/v3 (`packages`) record each importer (`""` for the root, the member's
/// path otherwise) with its declared edges, and every install location. The
/// edge resolves by Node's algorithm: `<importer>/node_modules/<L>`, then the
/// same under each ancestor directory, up to `node_modules/<L>`.
///
/// v1 (`dependencies` only) records what was installed but not what the
/// project declared, so it cannot tell a copy installed for `foo: ^1` from
/// one for today's `foo: ^2`; even a version inside today's range may have
/// been chosen for an older one. It answers nothing.
pub struct NpmLock(HashMap<String, NpmPackage>);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NpmDocument {
    lockfile_version: u64,
    packages: Option<HashMap<String, NpmPackage>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NpmPackage {
    #[serde(flatten)]
    edges: DeclaredEdges,
    name: Option<String>,
    version: Option<String>,
    resolved: Option<String>,
    #[serde(default)]
    link: bool,
    #[serde(default)]
    in_bundle: bool,
}

impl NpmLock {
    /// The inner `Err` is a lock that loaded but answers nothing.
    pub(super) fn parse(content: &str) -> Result<Result<Self, UnknownReason>> {
        anyhow::ensure!(
            content.trim_start().starts_with('{'),
            "expected an npm lock object"
        );
        let parsed: NpmDocument = serde_json::from_str(content)?;
        Ok(match parsed.lockfile_version {
            1 => {
                anyhow::ensure!(
                    parsed.packages.is_none(),
                    "npm lockfileVersion 1 has no packages map"
                );
                Err(UnknownReason::UnsupportedResolution(
                    "npm lockfileVersion 1 does not record the ranges the project declared; run `npm install --lockfile-version=3` (npm 8 or newer) to rewrite it"
                        .to_string(),
                ))
            }
            2 | 3 => Ok(Self(
                parsed
                    .packages
                    .context("npm lock is missing its packages map")?,
            )),
            // v4 introduced patched packages, which this reader cannot certify.
            version => anyhow::bail!("unsupported npm lockfileVersion {version}"),
        })
    }

    pub(super) fn lookup(&self, request: &Request<'_>) -> Resolution {
        let packages = &self.0;
        let importer = if request.importer == "." {
            ""
        } else {
            request.importer
        };
        let Some(record) = packages.get(importer) else {
            return consumer_missing();
        };
        record.edges.check(request, NPM_PRECEDENCE)?;

        // Node resolution: the importer's own node_modules, then each ancestor.
        let mut dir = importer;
        loop {
            let key = if dir.is_empty() {
                format!("node_modules/{}", request.local_key)
            } else {
                format!("{dir}/node_modules/{}", request.local_key)
            };
            if let Some(entry) = packages.get(&key) {
                return judge(Self::origin(entry, request), request.upstream);
            }
            if dir.is_empty() {
                return edge_missing();
            }
            dir = dir.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
    }

    fn origin<'a>(entry: &'a NpmPackage, request: &Request<'a>) -> Origin<'a> {
        if entry.link {
            let target = entry.resolved.as_deref().unwrap_or("?");
            return Origin::Source(format!("link to {target}"));
        }
        if entry.in_bundle {
            return Origin::Bundled;
        }
        Origin::Registry {
            // An aliased install records the real package under `name`.
            name: entry.name.as_deref().unwrap_or(request.local_key),
            version: entry.version.as_deref(),
            evidence: entry
                .resolved
                .as_deref()
                .map_or(Evidence::None, Evidence::Tarball),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod tests {
    use super::super::tests::{assert_lock_load_error, load, req, req_in, resolved};
    use super::super::{Group, LockfileType, consumer_missing, edge_missing, unreadable_version};
    use check_updates_core::installed::UnknownReason;

    pub(crate) const NPM_WORKSPACE: &str = r#"{
  "lockfileVersion": 3,
  "packages": {
    "": { "workspaces": ["packages/*"], "dependencies": { "lodash": "^3.10.0" } },
    "packages/a": { "dependencies": { "lodash": "^4.0.0", "local": "^1.0.0", "old": "npm:foo@^1" } },
    "packages/group/b": { "dependencies": { "lodash": "^4.0.0", "gitdep": "^1.0.0" } },
    "node_modules/lodash": { "version": "3.10.1", "resolved": "https://registry.npmjs.org/lodash/-/lodash-3.10.1.tgz" },
    "packages/a/node_modules/lodash": { "version": "4.17.21", "resolved": "https://registry.npmjs.org/lodash/-/lodash-4.17.21.tgz" },
    "packages/node_modules/lodash": { "version": "4.17.10", "resolved": "https://registry.npmjs.org/lodash/-/lodash-4.17.10.tgz" },
    "node_modules/local": { "link": true, "resolved": "packages/local" },
    "packages/local": { "version": "99.0.0" },
    "node_modules/old": { "name": "foo", "version": "1.4.0", "resolved": "https://registry.npmjs.org/foo/-/foo-1.4.0.tgz" },
    "node_modules/gitdep": { "version": "1.2.0", "resolved": "git+ssh://git@github.com/u/gitdep.git#abc" }
  }
}"#;

    #[test]
    fn npm_bundled_and_foreign_tarballs_are_not_registry_releases() {
        let lock = load(
            ".json",
            LockfileType::Npm,
            r#"{ "lockfileVersion": 3, "packages": {
                "": { "dependencies": { "a": "^1", "b": "^9" } },
                "node_modules/a": { "version": "1.0.0", "inBundle": true },
                "node_modules/b": { "version": "9.0.0", "resolved": "https://example.org/other/-/other-9.0.0.tgz" } } }"#,
        );
        assert!(matches!(
            lock.lookup(&req(".", "a", "^1")),
            Err(UnknownReason::OtherSource(_))
        ));
        assert!(matches!(
            lock.lookup(&req(".", "b", "^9")),
            Err(UnknownReason::OtherSource(_))
        ));
    }

    #[test]
    fn npm_member_local_copy_beats_the_hoisted_one() {
        let lock = load(".json", LockfileType::Npm, NPM_WORKSPACE);
        assert_eq!(
            lock.lookup(&req("packages/a", "lodash", "^4.0.0")),
            resolved("4.17.21")
        );
        assert_eq!(
            lock.lookup(&req(".", "lodash", "^3.10.0")),
            resolved("3.10.1")
        );
    }

    // Node walks every ancestor, so an intermediate node_modules wins over the
    // root one.
    #[test]
    fn npm_walks_every_ancestor_directory() {
        let lock = load(".json", LockfileType::Npm, NPM_WORKSPACE);
        assert_eq!(
            lock.lookup(&req("packages/group/b", "lodash", "^4.0.0")),
            resolved("4.17.10")
        );
    }

    #[test]
    fn npm_link_git_and_alias_are_checked_not_trusted() {
        let lock = load(".json", LockfileType::Npm, NPM_WORKSPACE);
        assert!(matches!(
            lock.lookup(&req("packages/a", "local", "^1.0.0")),
            Err(UnknownReason::OtherSource(_))
        ));
        assert!(matches!(
            lock.lookup(&req("packages/group/b", "gitdep", "^1.0.0")),
            Err(UnknownReason::OtherSource(_))
        ));
        let mut alias = req("packages/a", "old", "npm:foo@^1");
        alias.upstream = "foo";
        assert_eq!(lock.lookup(&alias), resolved("1.4.0"));
        alias.upstream = "bar";
        assert!(matches!(
            lock.lookup(&alias),
            Err(UnknownReason::OtherSource(_))
        ));
    }

    // npm writes `name` only for an alias, so a record without one is the
    // package of its install key, whatever tarball it carries.
    #[test]
    fn npm_alias_without_a_recorded_name_is_not_the_upstream() {
        let lock = load(
            ".json",
            LockfileType::Npm,
            r#"{ "lockfileVersion": 3, "packages": {
                "": { "dependencies": { "old": "npm:foo@^1" } },
                "node_modules/old": { "version": "1.2.3" } } }"#,
        );
        let mut alias = req(".", "old", "npm:foo@^1");
        alias.upstream = "foo";
        assert!(matches!(
            lock.lookup(&alias),
            Err(UnknownReason::OtherSource(_))
        ));
    }

    #[test]
    fn npm_requires_the_importer_and_the_edge() {
        let lock = load(".json", LockfileType::Npm, NPM_WORKSPACE);
        assert_eq!(
            lock.lookup(&req("packages/new", "lodash", "^4.0.0")),
            consumer_missing()
        );
        // Reachable through the hoisted copy, but packages/group/b never
        // declared it.
        assert_eq!(
            lock.lookup(&req("packages/group/b", "local", "^1.0.0")),
            edge_missing()
        );
    }

    // v1 has no record of the declared range: 4.17.20 fits both an old
    // `^4.0.0` and today's `~4.17.0`, so it proves neither.
    #[test]
    fn npm_v1_answers_nothing() {
        let lock = load(
            ".json",
            LockfileType::Npm,
            r#"{ "lockfileVersion": 1, "dependencies": {
                "lodash": { "version": "4.17.20" } } }"#,
        );
        assert!(matches!(
            lock.lookup(&req(".", "lodash", "^4.0.0")),
            Err(UnknownReason::UnsupportedResolution(_))
        ));
    }

    // Arborist loads dependencies, optionalDependencies, then
    // devDependencies, each replacing the edge before it.
    #[test]
    fn npm_proves_the_edge_in_the_group_that_takes_effect() {
        let lock = load(
            ".json",
            LockfileType::Npm,
            r#"{ "lockfileVersion": 3, "packages": {
                "": { "dependencies": { "foo": "^1", "both": "^1" },
                      "devDependencies": { "moved": "^1", "both": "^2" } },
                "node_modules/foo": { "version": "1.0.0" },
                "node_modules/moved": { "version": "1.0.0" },
                "node_modules/both": { "version": "2.0.0" } } }"#,
        );
        assert_eq!(
            lock.lookup(&req_in(".", "foo", "^1", Group::Prod, &[])),
            resolved("1.0.0")
        );
        // The manifest moved `moved` to dependencies, same range.
        assert!(matches!(
            lock.lookup(&req_in(".", "moved", "^1", Group::Prod, &[])),
            Err(UnknownReason::Stale(_))
        ));
        // The production declaration is shadowed by the dev one.
        assert!(matches!(
            lock.lookup(&req_in(".", "both", "^1", Group::Prod, &[Group::Dev])),
            Err(UnknownReason::UnsupportedResolution(_))
        ));
        assert_eq!(
            lock.lookup(&req_in(".", "both", "^2", Group::Dev, &[Group::Prod])),
            resolved("2.0.0")
        );
        // A dev declaration added since the install shadows `foo` now, even
        // though the lock still records it as the effective one.
        assert!(matches!(
            lock.lookup(&req_in(".", "foo", "^1", Group::Prod, &[Group::Dev])),
            Err(UnknownReason::UnsupportedResolution(_))
        ));
        // The lock's dev declaration shadowed the production one when it was
        // written; the manifest has since dropped it.
        assert!(matches!(
            lock.lookup(&req_in(".", "both", "^1", Group::Prod, &[])),
            Err(UnknownReason::Stale(_))
        ));
    }

    #[test]
    fn npm_unreadable_versions_are_reported_not_dropped() {
        let lock = load(
            ".json",
            LockfileType::Npm,
            r#"{ "lockfileVersion": 3, "packages": {
                "": { "dependencies": { "broken": "^1", "short": "^1" } },
                "node_modules/broken": { "version": "not-a-version" },
                "node_modules/short": { "version": "1.2" } } }"#,
        );
        assert_eq!(
            lock.lookup(&req(".", "broken", "^1")),
            unreadable_version("not-a-version".to_string())
        );
        assert_eq!(
            lock.lookup(&req(".", "short", "^1")),
            unreadable_version("1.2".to_string())
        );
    }

    #[test]
    fn malformed_or_unsupported_npm_locks_fail_to_load() {
        for body in [
            "[]",
            "{}",
            r#"{"lockfileVersion":2,"dependencies":{}}"#,
            r#"{"lockfileVersion":3,"packages":[]}"#,
            r#"{"lockfileVersion":3,"packages":{"":{"dependencies":{"a":4}}}}"#,
            r#"{"lockfileVersion":3,"packages":{"node_modules/a":{"link":"true"}}}"#,
            r#"{"lockfileVersion":1,"packages":{}}"#,
            r#"{"lockfileVersion":99,"packages":{}}"#,
        ] {
            assert_lock_load_error(".json", LockfileType::Npm, body);
        }
    }
}
