//! `package-lock.json` / `npm-shrinkwrap.json`.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::HashMap;

use super::{
    DeclaredEdges, Evidence, Identity, Origin, Request, Resolution, consumer_missing, edge_missing,
    judge, unreadable_version,
};
use crate::specifier::split_package;

/// v2/v3 (`packages`) record each importer (`""` for the root, the member's
/// path otherwise) with its declared edges, and every install location. The
/// edge resolves by Node's algorithm: `<importer>/node_modules/<L>`, then the
/// same under each ancestor directory, up to `node_modules/<L>`.
///
/// v1 (`dependencies` only) records the root project and nothing else, so
/// members have no importer.
pub struct NpmLock(NpmRecords);

enum NpmRecords {
    Packages(HashMap<String, NpmPackage>),
    Legacy(HashMap<String, NpmLegacyPackage>),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NpmDocument {
    lockfile_version: u64,
    packages: Option<HashMap<String, NpmPackage>>,
    #[serde(default)]
    dependencies: HashMap<String, NpmLegacyPackage>,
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

#[derive(Deserialize)]
struct NpmLegacyPackage {
    version: Option<String>,
    resolved: Option<String>,
    #[serde(default)]
    bundled: bool,
    #[serde(flatten)]
    _children: NpmLegacyChildren,
}

#[derive(Deserialize)]
struct NpmLegacyChildren {
    #[serde(default, rename = "dependencies")]
    _dependencies: HashMap<String, NpmLegacyPackage>,
}

impl NpmLock {
    pub(super) fn parse(content: &str) -> Result<Self> {
        anyhow::ensure!(
            content.trim_start().starts_with('{'),
            "expected an npm lock object"
        );
        let parsed: NpmDocument = serde_json::from_str(content)?;
        let records = match parsed.lockfile_version {
            1 => {
                anyhow::ensure!(
                    parsed.packages.is_none(),
                    "npm lockfileVersion 1 has no packages map"
                );
                NpmRecords::Legacy(parsed.dependencies)
            }
            2 | 3 => NpmRecords::Packages(
                parsed
                    .packages
                    .context("npm lock is missing its packages map")?,
            ),
            // v4 introduced patched packages, which this reader cannot certify.
            version => anyhow::bail!("unsupported npm lockfileVersion {version}"),
        };
        Ok(Self(records))
    }

    pub(super) fn lookup(&self, request: &Request<'_>) -> Resolution {
        match &self.0 {
            NpmRecords::Packages(packages) => Self::lookup_packages(packages, request),
            NpmRecords::Legacy(deps) => Self::lookup_legacy(deps, request),
        }
    }

    fn lookup_packages(
        packages: &HashMap<String, NpmPackage>,
        request: &Request<'_>,
    ) -> Resolution {
        let importer = if request.importer == "." {
            ""
        } else {
            request.importer
        };
        let Some(record) = packages.get(importer) else {
            return consumer_missing();
        };
        record.edges.check(request)?;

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
            identity: Identity::Named(entry.name.as_deref().unwrap_or(request.local_key)),
            version: entry.version.as_deref(),
            evidence: entry
                .resolved
                .as_deref()
                .map_or(Evidence::None, Evidence::Tarball),
        }
    }

    fn lookup_legacy(
        deps: &HashMap<String, NpmLegacyPackage>,
        request: &Request<'_>,
    ) -> Resolution {
        if request.importer != "." {
            return consumer_missing();
        }
        let Some(entry) = deps.get(request.local_key) else {
            return edge_missing();
        };
        if entry.bundled {
            return judge(Origin::Bundled, request.upstream);
        }
        let Some(version) = entry.version.as_deref() else {
            return unreadable_version("<no version>".to_string());
        };
        // v1 writes an alias as `npm:<upstream>@<version>`; a bare version is
        // the package installed under the local key.
        let (identity, version) = match version.strip_prefix("npm:") {
            Some(alias) => match split_package(alias) {
                Some((name, version)) => (Identity::Named(name), version),
                None => (Identity::Unreadable(version), version),
            },
            None => (Identity::Named(request.local_key), version),
        };
        let origin = Origin::Registry {
            identity,
            version: Some(version),
            evidence: entry
                .resolved
                .as_deref()
                .map_or(Evidence::None, Evidence::Tarball),
        };
        judge(origin, request.upstream)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod tests {
    use super::super::tests::{assert_lock_load_error, load, req, resolved};
    use super::super::{LockfileType, consumer_missing, edge_missing, unreadable_version};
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

    #[test]
    fn npm_v1_answers_for_the_root_only() {
        let lock = load(
            ".json",
            LockfileType::Npm,
            r#"{ "lockfileVersion": 1, "dependencies": {
                "lodash": { "version": "4.17.20" },
                "old": { "version": "npm:foo@1.0.0" } } }"#,
        );
        assert_eq!(
            lock.lookup(&req(".", "lodash", "^4.0.0")),
            resolved("4.17.20")
        );
        assert_eq!(
            lock.lookup(&req("packages/a", "lodash", "^4.0.0")),
            consumer_missing()
        );
        let mut alias = req(".", "old", "npm:foo@^1");
        alias.upstream = "foo";
        assert_eq!(lock.lookup(&alias), resolved("1.0.0"));

        let bundled = load(
            ".json",
            LockfileType::Npm,
            r#"{ "lockfileVersion": 1, "dependencies": {
                "old": { "version": "npm:foo@1.0.0", "bundled": true },
                "far": { "version": "npm:foo@1.0.0", "resolved": "https://example.org/x/-/x-1.0.0.tgz" },
                "pub": { "version": "1.0.0", "resolved": "https://registry.npmjs.org/foo/-/foo-1.0.0.tgz" } } }"#,
        );
        assert!(matches!(
            bundled.lookup(&alias),
            Err(UnknownReason::OtherSource(_))
        ));
        let mut far = req(".", "far", "npm:foo@^1");
        far.upstream = "foo";
        assert!(matches!(
            bundled.lookup(&far),
            Err(UnknownReason::OtherSource(_))
        ));
        // A bare v1 version is the package of its key; a tarball of foo does
        // not make it a record of the alias.
        let mut public = req(".", "pub", "npm:foo@^1");
        public.upstream = "foo";
        assert!(matches!(
            bundled.lookup(&public),
            Err(UnknownReason::OtherSource(_))
        ));

        // `lodash` was a plain install; a manifest that now aliases it to foo
        // must not be told foo is at lodash's version.
        let mut renamed = req(".", "lodash", "npm:foo@^1");
        renamed.upstream = "foo";
        assert!(matches!(
            lock.lookup(&renamed),
            Err(UnknownReason::OtherSource(_))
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
            r#"{"lockfileVersion":1,"dependencies":{"a":[]}}"#,
            r#"{"lockfileVersion":99,"packages":{}}"#,
        ] {
            assert_lock_load_error(".json", LockfileType::Npm, body);
        }
    }
}
