//! Text `bun.lock` (JSONC).

use anyhow::Result;
use check_updates_core::installed::UnknownReason;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};

use super::{
    BUN_PRECEDENCE, DeclaredEdges, Evidence, Origin, Request, Resolution, consumer_missing,
    edge_missing, judge, strip_peer_suffix, unreadable_version,
};
use crate::specifier::split_package;

/// `workspaces[k]` is importer `k`'s manifest (`""` for the root), so it says
/// which edges exist. `packages` is keyed by install path: a member's
/// non-hoisted copy lives at `<member name>/<L>`, the hoisted one at `<L>`.
/// When the member's name is also taken by an unrelated root package, bun
/// prefixes the member's paths with `./` so they do not collide; that case is
/// recognized from `packages[<member name>]` not being the workspace itself.
pub struct BunLock {
    workspaces: HashMap<String, BunWorkspace>,
    packages: HashMap<String, BunPackage>,
    /// `patchedDependencies` keys: `<name>@<version>` of the resolved package.
    patched: HashSet<String>,
    unsupported_config: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BunDocument {
    lockfile_version: u64,
    #[serde(default)]
    config_version: u64,
    workspaces: HashMap<String, BunWorkspace>,
    // Bun treats an omitted packages map as empty.
    #[serde(default)]
    packages: HashMap<String, BunPackage>,
    #[serde(default)]
    patched_dependencies: HashMap<String, serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct BunWorkspace {
    #[serde(flatten)]
    edges: DeclaredEdges,
    name: Option<String>,
}

struct BunPackage {
    descriptor: String,
    /// The second tuple field when it is a string. For a registry tuple it is
    /// the tarball URL, empty when the configured default registry served it.
    tarball: Option<String>,
}

impl<'de> Deserialize<'de> for BunPackage {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PackageVisitor;

        impl<'de> serde::de::Visitor<'de> for PackageVisitor {
            type Value = BunPackage;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a Bun package array beginning with a descriptor string")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let descriptor = seq
                    .next_element()?
                    .ok_or_else(|| serde::de::Error::invalid_length(0, &self))?;
                // The remaining fields are source-specific. The descriptor
                // establishes name and version for registry tuples; the URL
                // field, or project registry selectors when it is empty,
                // establish the registry.
                let tarball = match seq.next_element::<serde_json::Value>()? {
                    Some(serde_json::Value::String(url)) => Some(url),
                    _ => None,
                };
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                Ok(BunPackage {
                    descriptor,
                    tarball,
                })
            }
        }

        deserializer.deserialize_seq(PackageVisitor)
    }
}

impl BunLock {
    pub(super) fn parse(content: &str) -> Result<Self> {
        let content = crate::jsonc::strip_jsonc(content);
        anyhow::ensure!(
            content.trim_start().starts_with('{'),
            "expected a Bun lock object"
        );
        let parsed: BunDocument = serde_json::from_str(&content)?;
        // v2 keeps v1's layout. v3 introduces scoped overrides, which this
        // reader does not model.
        anyhow::ensure!(
            parsed.lockfile_version <= 2,
            "unsupported Bun lockfileVersion {}",
            parsed.lockfile_version
        );
        // configVersion selects install defaults independently of the format.
        Ok(Self {
            workspaces: parsed.workspaces,
            packages: parsed.packages,
            patched: parsed.patched_dependencies.into_keys().collect(),
            unsupported_config: (parsed.config_version > 1).then_some(parsed.config_version),
        })
    }

    fn descriptor(&self, key: &str) -> Option<&str> {
        self.packages
            .get(key)
            .map(|package| package.descriptor.as_str())
    }

    pub(super) fn lookup(&self, request: &Request<'_>) -> Resolution {
        let importer = if request.importer == "." {
            ""
        } else {
            request.importer
        };
        if let Some(version) = self.unsupported_config {
            return Err(UnknownReason::UnsupportedResolution(format!(
                "bun.lock configVersion {version} is newer than ncu understands"
            )));
        }
        let Some(workspace) = self.workspaces.get(importer) else {
            return consumer_missing();
        };
        workspace.edges.check(request, BUN_PRECEDENCE)?;

        let local = request.local_key;
        let mut keys = Vec::new();
        if !importer.is_empty() {
            let Some(name) = workspace.name.as_deref() else {
                return Err(UnknownReason::UnclearOwnership(
                    "bun.lock records this workspace without a name".to_string(),
                ));
            };
            let is_workspace = self
                .descriptor(name)
                .is_some_and(|d| d.starts_with(&format!("{name}@workspace:")));
            if is_workspace {
                keys.push(format!("{name}/{local}"));
            } else {
                keys.push(format!("./{name}/{local}"));
            }
        }
        keys.push(local.to_string());

        for key in &keys {
            if let Some(package) = self.packages.get(key) {
                let Some(origin) = self.origin(package) else {
                    return unreadable_version(package.descriptor.clone());
                };
                return judge(origin, request.upstream);
            }
        }
        edge_missing()
    }

    fn origin<'a>(&self, package: &'a BunPackage) -> Option<Origin<'a>> {
        let (name, version) = split_package(&package.descriptor)?;
        let version = strip_peer_suffix(version);
        // Any protocol (`workspace:`, `github:`, a URL) is a source; bare
        // registry entries carry only the version.
        if version.contains(':') || version.contains('/') {
            return Some(Origin::Source(version.to_string()));
        }
        // Bun keys a patch by the resolved package, not the declaring alias.
        if self.patched.contains(&format!("{name}@{version}")) {
            return Some(Origin::Source(format!(
                "a patched copy of {name}@{version}"
            )));
        }
        Some(Origin::Registry {
            name,
            version: Some(version),
            evidence: match package.tarball.as_deref() {
                None | Some("") => Evidence::None,
                Some(url) => Evidence::Tarball(url),
            },
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::tests::{assert_lock_load_error, load, req, req_in, resolved};
    use super::super::{Group, LockfileType, consumer_missing};
    use check_updates_core::installed::UnknownReason;

    #[test]
    fn bun_member_and_root_resolution() {
        let lock = load(
            ".lock",
            LockfileType::Bun,
            r#"{
  // bun lockfile
  "lockfileVersion": 1,
  "workspaces": {
    "": { "name": "root", "dependencies": { "lodash": "^4.17.0" }, },
    "packages/a": { "name": "a", "dependencies": { "lodash": "^3.0.0", "b": "workspace:*" } },
  },
  "packages": {
    "a": ["a@workspace:packages/a"],
    "b": ["b@workspace:packages/b"],
    "lodash": ["lodash@4.17.21", "", {}, "sha512-abc"],
    "a/lodash": ["lodash@3.10.1", "", {}, "sha512-def"],
  },
}"#,
        );
        assert_eq!(
            lock.lookup(&req(".", "lodash", "^4.17.0")),
            resolved("4.17.21")
        );
        assert_eq!(
            lock.lookup(&req("packages/a", "lodash", "^3.0.0")),
            resolved("3.10.1")
        );
        assert!(matches!(
            lock.lookup(&req("packages/a", "b", "workspace:*")),
            Err(UnknownReason::OtherSource(_))
        ));
        assert_eq!(
            lock.lookup(&req("packages/z", "lodash", "^3.0.0")),
            consumer_missing()
        );
    }

    // Bun's precedence between groups is not modelled, so a name in two
    // groups of either the manifest or the lock is not answered; one group
    // must be the declaration's own.
    #[test]
    fn bun_proves_the_edge_in_its_own_group_and_skips_patches() {
        let lock = load(
            ".lock",
            LockfileType::Bun,
            r#"{"lockfileVersion":1,"workspaces":{"":{
                  "dependencies":{"foo":"^1","both":"^1","old":"npm:pat@^1"},
                  "devDependencies":{"moved":"^1","both":"^1"}}},
                "patchedDependencies":{"pat@1.0.0":"patches/pat.patch"},
                "packages":{
                  "foo":["foo@1.0.0","",{},"x"],
                  "moved":["moved@1.0.0","",{},"x"],
                  "both":["both@1.0.0","",{},"x"],
                  "old":["pat@1.0.0","",{},"x"]}}"#,
        );
        assert_eq!(
            lock.lookup(&req_in(".", "foo", "^1", Group::Prod, &[])),
            resolved("1.0.0")
        );
        assert!(matches!(
            lock.lookup(&req_in(".", "foo", "^1", Group::Prod, &[Group::Dev])),
            Err(UnknownReason::Ambiguous(_))
        ));
        assert!(matches!(
            lock.lookup(&req_in(".", "moved", "^1", Group::Prod, &[])),
            Err(UnknownReason::Stale(_))
        ));
        assert!(matches!(
            lock.lookup(&req_in(".", "both", "^1", Group::Prod, &[])),
            Err(UnknownReason::Ambiguous(_))
        ));
        let mut alias = req(".", "old", "npm:pat@^1");
        alias.upstream = "pat";
        assert!(matches!(
            lock.lookup(&alias),
            Err(UnknownReason::OtherSource(_))
        ));
    }

    // A registry tuple's URL is checked like any tarball, whatever the
    // project config says: it must be the public release of this package.
    #[test]
    fn bun_tarball_field_must_be_the_public_release() {
        let lock = load(
            ".lock",
            LockfileType::Bun,
            r#"{"lockfileVersion":1,"workspaces":{"":{"dependencies":{"foo":"^1","bar":"^1","baz":"^1","qux":"^1"}}},
                "packages":{
                  "foo":["foo@1.2.3","https://private.example/foo/-/foo-1.2.3.tgz",{},"x"],
                  "bar":["bar@1.0.0","https://registry.npmjs.org/bar/-/bar-1.0.0.tgz",{},"x"],
                  "baz":["baz@1.2.3","https://registry.npmjs.org/other/-/other-9.0.0.tgz",{},"x"],
                  "qux":["other@1.2.3","https://mirror.example/other/-/other-1.2.3.tgz",{},"x"]}}"#,
        );
        assert!(matches!(
            lock.lookup(&req(".", "foo", "^1")),
            Err(UnknownReason::UnverifiedRegistry(_))
        ));
        assert_eq!(lock.lookup(&req(".", "bar", "^1")), resolved("1.0.0"));
        assert!(matches!(
            lock.lookup(&req(".", "baz", "^1")),
            Err(UnknownReason::OtherSource(_))
        ));
        // An alias on a foreign host is reported as another package, not as
        // an unverified registry that would drop the row from checking.
        assert!(matches!(
            lock.lookup(&req(".", "qux", "^1")),
            Err(UnknownReason::OtherSource(_))
        ));
    }

    // A workspace named like an unrelated root package: its paths are `./`
    // prefixed, and `foo/bar` belongs to the registry `foo`, not to it.
    #[test]
    fn bun_name_collision_uses_dot_prefixed_paths() {
        let lock = load(
            ".lock",
            LockfileType::Bun,
            r#"{
  "lockfileVersion": 1,
  "workspaces": {
    "": { "dependencies": { "foo": "^1.0.0" } },
    "packages/foo": { "name": "foo", "dependencies": { "bar": "^1.0.0" } }
  },
  "packages": {
    "foo": ["foo@1.0.0", "", {}, "x"],
    "foo/bar": ["bar@2.0.0", "", {}, "x"],
    "./foo/bar": ["bar@1.5.0", "", {}, "x"],
    "bar": ["bar@1.0.0", "", {}, "x"]
  }
}"#,
        );
        // The member's own `./foo/bar`, not registry foo's `foo/bar`.
        assert_eq!(
            lock.lookup(&req("packages/foo", "bar", "^1.0.0")),
            resolved("1.5.0")
        );
    }

    #[test]
    fn bun_collision_without_a_local_copy_falls_back_to_the_hoisted_one() {
        let lock = load(
            ".lock",
            LockfileType::Bun,
            r#"{
  "lockfileVersion": 1,
  "configVersion": 1,
  "workspaces": {
    "": { "dependencies": { "foo": "^1.0.0" } },
    "packages/foo": { "name": "foo", "dependencies": { "bar": "^1.0.0" } }
  },
  "packages": {
    "foo": ["foo@1.0.0", "", {}, "x"],
    "foo/bar": ["bar@2.0.0", "", {}, "x"],
    "bar": ["bar@1.0.0", "", {}, "x"]
  }
}"#,
        );
        assert_eq!(
            lock.lookup(&req("packages/foo", "bar", "^1.0.0")),
            resolved("1.0.0")
        );
    }

    #[test]
    fn bun_unknown_config_version_is_unknown() {
        let lock = load(
            ".lock",
            LockfileType::Bun,
            r#"{ "lockfileVersion": 1, "configVersion": 7, "workspaces": { "": { "dependencies": { "a": "^1" } } },
                 "packages": { "a": ["a@1.0.0", "", {}, "x"] } }"#,
        );
        assert!(lock.lookup(&req(".", "a", "^1")).is_err());
    }

    #[test]
    fn binary_bun_lockfile_is_unknown_for_everything() {
        let lock = load(".lockb", LockfileType::Bun, "");
        assert!(matches!(
            lock.lookup(&req(".", "x", "^1")),
            Err(UnknownReason::UnreadableLock(_))
        ));
    }

    #[test]
    fn malformed_or_unsupported_bun_locks_fail_to_load() {
        for body in [
            "[]",
            "{}",
            r#"{"lockfileVersion":1,"workspaces":{"":[]}}"#,
            r#"{"lockfileVersion":1,"workspaces":{},"packages":[]}"#,
            r#"{"lockfileVersion":1,"workspaces":{},"packages":{"a":[]}}"#,
            r#"{"lockfileVersion":1,"workspaces":{},"packages":{"a":[4]}}"#,
            r#"{"lockfileVersion":1,"configVersion":"1","workspaces":{}}"#,
            r#"{"lockfileVersion":99,"workspaces":{}}"#,
        ] {
            assert_lock_load_error(".lock", LockfileType::Bun, body);
        }
    }
}
