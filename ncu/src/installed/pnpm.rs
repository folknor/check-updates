//! `pnpm-lock.yaml`.

use anyhow::Result;
use check_updates_core::installed::UnknownReason;
use std::collections::{HashMap, HashSet};

use super::{
    Evidence, Group, Origin, PNPM_PRECEDENCE, Request, Resolution, consumer_missing, edge_missing,
    is_npm_release, is_source, judge, other_group_reason, stale, unreadable_version,
};
use crate::specifier::split_package;

/// `importers[k]` records every declared edge of importer `k`, under the
/// group whose declaration took effect, with the version it resolved to,
/// which is exactly the question asked. Pre-workspace lock files keep the
/// root's edges at the top level instead, which is read as importer `"."`.
///
/// The importer version is a reference to a package record: v9 keeps the
/// peer-resolved instance in `snapshots` and the package's `resolution` in
/// `packages`; v5 and v6 key `packages` by the full reference. The resolution
/// says where the release came from: a tarball URL is checked like any other,
/// a git or directory source is not a registry release, and an integrity
/// hash alone means the registry pnpm was configured with, which project
/// registry selectors gate before any lookup.
pub struct PnpmLock {
    importers: HashMap<String, [HashMap<String, PnpmEdge>; 3]>,
    /// The lockfileVersion major, when it is one of the formats read here.
    major: Option<u8>,
    packages: HashMap<String, serde_yaml::Value>,
    snapshots: HashSet<String>,
}

/// One recorded edge. Kept even when it cannot be decoded, so a malformed
/// copy in another group still counts as a second record of the name.
struct PnpmEdge {
    /// Newer formats store this inline; v5 stores it in a separate map.
    specifier: Option<String>,
    version: Option<String>,
}

impl PnpmLock {
    pub(super) fn parse(content: &str) -> Result<Self> {
        let parsed: serde_yaml::Value = serde_yaml::from_str(content)?;
        let version = match parsed.get("lockfileVersion") {
            Some(serde_yaml::Value::Number(version)) => Some(version.to_string()),
            Some(serde_yaml::Value::String(version)) => Some(version.clone()),
            _ => None,
        };
        let major = match version.as_deref().and_then(|v| v.split('.').next()) {
            Some("5") => Some(5),
            Some("6") => Some(6),
            Some("9") => Some(9),
            _ => None,
        };
        let v5 = major == Some(5);
        let mut importers = HashMap::new();
        match parsed.get("importers") {
            Some(serde_yaml::Value::Mapping(map)) => {
                for (key, importer) in map {
                    if let Some(key) = key.as_str() {
                        importers.insert(key.to_string(), Self::edges(importer, v5));
                    }
                }
            }
            Some(_) => anyhow::bail!("pnpm lock `importers` is not a map"),
            None => {
                importers.insert(".".to_string(), Self::edges(&parsed, v5));
            }
        }
        let keys = |field: &str| {
            parsed
                .get(field)
                .and_then(|v| v.as_mapping())
                .into_iter()
                .flatten()
                .filter_map(|(key, value)| Some((key.as_str()?.to_string(), value.clone())))
        };
        Ok(Self {
            importers,
            major,
            packages: keys("packages").collect(),
            snapshots: keys("snapshots")
                .filter(|(_, value)| value.is_mapping())
                .map(|(key, _)| key)
                .collect(),
        })
    }

    fn legacy_paths(&self) -> bool {
        matches!(self.major, Some(5 | 6))
    }

    /// `v5`: the lock is lockfileVersion 5, the only format whose edges are
    /// bare version strings with the specifiers in a separate map.
    fn edges(importer: &serde_yaml::Value, v5: bool) -> [HashMap<String, PnpmEdge>; 3] {
        let mut groups: [HashMap<String, PnpmEdge>; 3] = Default::default();
        // In v5 the declared specifiers live in a separate map beside the
        // edges rather than inline in each one.
        let specifiers = importer
            .get("specifiers")
            .and_then(|v| v.as_mapping())
            .filter(|_| v5);
        for group in Group::ALL {
            let edges = &mut groups[group as usize];
            let Some(map) = importer.get(group.field()).and_then(|v| v.as_mapping()) else {
                continue;
            };
            for (name, entry) in map {
                let Some(name) = name.as_str() else { continue };
                // v6/v9: { specifier, version } with nothing outside it; v5:
                // a bare version string, its specifier in the separate map.
                // The other format's shape decodes to nothing.
                let (specifier, version) = if v5 {
                    (
                        specifiers
                            .and_then(|s| s.get(serde_yaml::Value::from(name)))
                            .and_then(|v| v.as_str()),
                        entry.as_str(),
                    )
                } else {
                    (
                        entry.get("specifier").and_then(|v| v.as_str()),
                        entry.get("version").and_then(|v| v.as_str()),
                    )
                };
                edges.insert(
                    name.to_string(),
                    PnpmEdge {
                        specifier: specifier.map(str::to_string),
                        version: version.map(str::to_string),
                    },
                );
            }
        }
        groups
    }

    pub(super) fn lookup(&self, request: &Request<'_>) -> Resolution {
        request.check_effective(PNPM_PRECEDENCE)?;
        let Some(groups) = self.importers.get(request.importer) else {
            return consumer_missing();
        };
        // pnpm records a name under the one group that took effect.
        let recorded: Vec<Group> = Group::ALL
            .into_iter()
            .filter(|g| groups[*g as usize].contains_key(request.local_key))
            .collect();
        let group = match recorded[..] {
            [] => return edge_missing(),
            [group] => group,
            _ => {
                return Err(UnknownReason::UnreadableEntry(
                    "the lock file records this dependency in more than one group".to_string(),
                ));
            }
        };
        if group != request.group {
            return Err(other_group_reason(group, request));
        }
        let edge = &groups[group as usize][request.local_key];
        // Without the declared specifier there is no proof the edge belongs to
        // the current declaration rather than an older one. pnpm records the
        // manifest value verbatim and validates its lock by exact equality, so
        // the comparison is exact: trimming would let an edited value match.
        match edge.specifier.as_deref() {
            Some(s) if s == request.raw_spec => {}
            Some(_) => return stale(),
            None => {
                return Err(UnknownReason::UnsupportedResolution(
                    "the lock file does not record which range this edge was resolved for"
                        .to_string(),
                ));
            }
        }
        let Some(reference) = edge.version.as_deref() else {
            return unreadable_version("<no version>".to_string());
        };
        let Some(origin) = self.origin(reference, request) else {
            return unreadable_version(reference.to_string());
        };
        let origin = match origin {
            Origin::Registry { name, version, .. } => {
                self.package_origin(reference, name, version)?
            }
            origin => origin,
        };
        judge(origin, request.upstream)
    }

    /// Join a registry reference to its package record and read where the
    /// release came from. `reference` is the importer's version as written;
    /// `name` the package it names, `version` its release.
    fn package_origin<'a>(
        &'a self,
        reference: &'a str,
        name: &'a str,
        version: Option<&'a str>,
    ) -> Result<Origin<'a>, UnknownReason> {
        // An alias reference spells the target first: `foo@1.2.0(...)`.
        let rest = reference
            .strip_prefix(name)
            .and_then(|r| r.strip_prefix('@'))
            .unwrap_or(reference);
        let key = match self.major {
            Some(5 | 6) if reference.starts_with('/') => reference.to_string(),
            Some(5) => format!("/{name}/{rest}"),
            Some(6) => format!("/{name}@{rest}"),
            Some(9) => {
                // The snapshot is the peer-resolved instance the importer
                // uses; the package record holds what all instances share.
                let instance = format!("{name}@{rest}");
                if !self.snapshots.contains(&instance) {
                    return Err(UnknownReason::UnreadableEntry(format!(
                        "the lock file has no snapshot {instance:?} for this dependency"
                    )));
                }
                format!("{name}@{}", rest.split('(').next().unwrap_or(rest))
            }
            _ => {
                return Err(UnknownReason::UnsupportedResolution(
                    "ncu does not read package records for this pnpm lockfileVersion".to_string(),
                ));
            }
        };
        let Some(record) = self.packages.get(&key) else {
            return Err(UnknownReason::UnreadableEntry(format!(
                "the lock file has no package record {key:?} for this dependency"
            )));
        };
        if record.get("patched").and_then(serde_yaml::Value::as_bool) == Some(true) {
            return Ok(Origin::Source(format!("a patched copy ({key})")));
        }
        let Some(resolution) = record.get("resolution").and_then(|r| r.as_mapping()) else {
            return Err(UnknownReason::UnreadableEntry(format!(
                "the lock file's package record {key:?} has no resolution"
            )));
        };
        let field = |name: &str| resolution.get(serde_yaml::Value::from(name));
        // A git, directory or sub-path tarball resolution is a source, even
        // when it also names a tarball.
        if field("type").is_some() || field("path").is_some() {
            return Ok(Origin::Source(format!("a non-registry resolution ({key})")));
        }
        // pnpm 7 records the registry a release came from when it is not the
        // one the lock was resolved against.
        if let Some(registry) = field("registry") {
            let public = registry
                .as_str()
                .and_then(|r| reqwest::Url::parse(r).ok())
                .is_some_and(|url| {
                    matches!(url.scheme(), "http" | "https")
                        && crate::npm::is_public_registry_host(&url)
                });
            if !public {
                return Err(UnknownReason::UnverifiedRegistry(format!(
                    "the lock file's package record {key:?} names a registry outside the known public npm endpoints"
                )));
            }
        }
        let evidence = match field("tarball").map(|t| t.as_str()) {
            Some(Some(url)) => Evidence::Tarball(url),
            Some(None) => {
                return Err(UnknownReason::UnreadableEntry(format!(
                    "the lock file's package record {key:?} has an unreadable tarball"
                )));
            }
            None if field("integrity").and_then(|i| i.as_str()).is_some() => Evidence::None,
            None => {
                return Err(UnknownReason::UnreadableEntry(format!(
                    "the lock file's package record {key:?} has an unreadable resolution"
                )));
            }
        };
        Ok(Origin::Registry {
            name,
            version,
            evidence,
        })
    }

    /// Read an importer version: `1.2.3`, `name@1.2.3` (an alias), a source,
    /// or a v5/v6 registry-relative locator, each with optional
    /// parenthesised groups after it. `None` for a registry-style version
    /// whose groups are unbalanced.
    fn origin<'a>(&self, version: &'a str, request: &Request<'a>) -> Option<Origin<'a>> {
        let groups = split_groups(version);
        // A top-level patch group marks a patched copy of the package; a
        // nested one belongs to a peer and says nothing about this one.
        if let Some((_, groups)) = &groups
            && groups.iter().any(|group| group.starts_with("patch_hash="))
        {
            return Some(Origin::Source(format!("a patched copy ({version})")));
        }
        let registry = |name, version| Origin::Registry {
            name,
            version: Some(version),
            evidence: Evidence::None,
        };
        if let Some((raw, _)) = &groups
            && let Some(path) = raw.strip_prefix('/')
            && self.legacy_paths()
        {
            // Registry-relative locators use /name/version in v5 and
            // /name@version in v6. Require a package name and a release
            // before interpreting a leading slash as anything other than a
            // path.
            let locator = path
                .rsplit_once('/')
                .filter(|(name, _)| valid_pnpm_name(name))
                .or_else(|| split_package(path));
            if let Some((name, version)) = locator
                && valid_pnpm_name(name)
            {
                let version = strip_legacy_peer_suffix(version);
                if is_npm_release(version) {
                    return Some(registry(name, version));
                }
            }
        }
        // A source is recognized on the whole value: a path may itself hold
        // parentheses (`file:vendor/(kit)/`), which are not peer groups.
        if is_source(version) {
            return Some(Origin::Source(version.to_string()));
        }
        let (raw, _) = groups?;
        // Check a bare legacy peer suffix before treating its @ as the
        // separator in an alias. Underscores in package names are valid.
        if self.legacy_paths() {
            let bare = strip_legacy_peer_suffix(raw);
            if bare != raw {
                return Some(registry(request.local_key, bare));
            }
        }
        Some(match split_package(raw) {
            Some((name, version)) => registry(name, version),
            None => registry(request.local_key, raw),
        })
    }
}

/// Split `head(group)(group)` into the head and its top-level groups.
fn split_groups(text: &str) -> Option<(&str, Vec<&str>)> {
    let head_end = text.find('(').unwrap_or(text.len());
    let mut groups = Vec::new();
    let mut depth = 0usize;
    let mut start = head_end;
    for (index, c) in text[head_end..].char_indices() {
        let index = head_end + index;
        match c {
            '(' => {
                if depth == 0 {
                    start = index + 1;
                }
                depth += 1;
            }
            ')' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    groups.push(&text[start..index]);
                }
            }
            _ if depth == 0 => return None,
            _ => {}
        }
    }
    (depth == 0).then_some((&text[..head_end], groups))
}

fn valid_pnpm_name(name: &str) -> bool {
    let valid_part = |part: &str| {
        !part.is_empty()
            && !part.starts_with('.')
            && part
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-' | b'~'))
    };
    if let Some(scoped) = name.strip_prefix('@') {
        scoped
            .split_once('/')
            .is_some_and(|(scope, name)| valid_part(scope) && valid_part(name))
    } else {
        valid_part(name)
    }
}

/// v5 appends peers to a version with `_`: `1.2.0_react@17.0.2`.
fn strip_legacy_peer_suffix(raw: &str) -> &str {
    match raw.split_once('_') {
        Some((version, suffix)) if !suffix.is_empty() && is_npm_release(version) => version,
        _ => raw,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod tests {
    use super::super::tests::{assert_lock_load_error, load, req, req_in, resolved};
    use super::super::{Group, LockfileType, consumer_missing, edge_missing, stale};
    use super::split_groups;
    use check_updates_core::installed::UnknownReason;

    pub(crate) const PNPM_WORKSPACE: &str = r"lockfileVersion: '9.0'
importers:
  .:
    devDependencies:
      biome:
        specifier: ^2.6.7
        version: 2.6.7
  packages/core:
    dependencies:
      marked:
        specifier: ^18.0.13
        version: 18.2.0
      marked-footnote:
        specifier: ^1.4.0
        version: 1.4.0(marked@18.2.0)
      pdf:
        specifier: workspace:*
        version: link:../pdf
      lib:
        specifier: github:folknor/lib#abc
        version: https://codeload.github.com/folknor/lib/tar.gz/abc
      old:
        specifier: npm:foo@^1.0.0
        version: foo@1.2.0
      patched:
        specifier: ^1.0.0
        version: 1.0.0(patch_hash=abc123)(react@18.2.0)
      peer-patched:
        specifier: ^1.0.0
        version: 1.0.0(react@18.2.0(patch_hash=abc123))
      kit:
        specifier: file:vendor/(kit)
        version: file:vendor/(kit)/
packages:
  biome@2.6.7:
    resolution: {integrity: sha512-a}
  marked@18.2.0:
    resolution: {integrity: sha512-b}
  marked@17.0.0:
    resolution: {integrity: sha512-c}
  marked-footnote@1.4.0:
    resolution: {integrity: sha512-d}
  foo@1.2.0:
    resolution: {integrity: sha512-e}
  peer-patched@1.0.0:
    resolution: {integrity: sha512-f}
snapshots:
  biome@2.6.7: {}
  marked@18.2.0: {}
  marked-footnote@1.4.0(marked@18.2.0): {}
  foo@1.2.0: {}
  peer-patched@1.0.0(react@18.2.0(patch_hash=abc123)): {}
";

    // The mdforge case: a member's edge resolves through its own importer, not
    // the root's, and not the highest copy anywhere in the file.
    #[test]
    fn pnpm_member_resolves_through_its_own_importer() {
        let lock = load(".yaml", LockfileType::Pnpm, PNPM_WORKSPACE);
        assert_eq!(
            lock.lookup(&req("packages/core", "marked", "^18.0.13")),
            resolved("18.2.0")
        );
        assert_eq!(
            lock.lookup(&req("packages/core", "marked-footnote", "^1.4.0")),
            resolved("1.4.0")
        );
        assert_eq!(
            lock.lookup(&req_in(".", "biome", "^2.6.7", Group::Dev, &[])),
            resolved("2.6.7")
        );
    }

    #[test]
    fn pnpm_never_borrows_from_another_importer() {
        let lock = load(".yaml", LockfileType::Pnpm, PNPM_WORKSPACE);
        assert_eq!(lock.lookup(&req(".", "marked", "^18.0.0")), edge_missing());
        assert_eq!(
            lock.lookup(&req("packages/new", "marked", "^18.0.0")),
            consumer_missing()
        );
    }

    #[test]
    fn pnpm_links_and_tarballs_are_sources_not_versions() {
        let lock = load(".yaml", LockfileType::Pnpm, PNPM_WORKSPACE);
        assert!(matches!(
            lock.lookup(&req("packages/core", "pdf", "workspace:*")),
            Err(UnknownReason::OtherSource(_))
        ));
        assert!(matches!(
            lock.lookup(&req("packages/core", "lib", "github:folknor/lib#abc")),
            Err(UnknownReason::OtherSource(_))
        ));
        // Parentheses in a path are not peer groups.
        assert!(matches!(
            lock.lookup(&req("packages/core", "kit", "file:vendor/(kit)")),
            Err(UnknownReason::OtherSource(_))
        ));
    }

    #[test]
    fn pnpm_patched_copies_are_not_registry_releases() {
        let lock = load(".yaml", LockfileType::Pnpm, PNPM_WORKSPACE);
        assert!(matches!(
            lock.lookup(&req("packages/core", "patched", "^1.0.0")),
            Err(UnknownReason::OtherSource(_))
        ));
        // The patch belongs to the peer, not to this package.
        assert_eq!(
            lock.lookup(&req("packages/core", "peer-patched", "^1.0.0")),
            resolved("1.0.0")
        );
    }

    // pnpm compares the recorded specifier with the manifest value exactly.
    #[test]
    fn pnpm_specifier_comparison_is_exact() {
        let lock = load(".yaml", LockfileType::Pnpm, PNPM_WORKSPACE);
        assert_eq!(
            lock.lookup(&req("packages/core", "marked", " ^18.0.13")),
            stale()
        );
    }

    #[test]
    fn pnpm_alias_checks_the_upstream_identity() {
        let lock = load(".yaml", LockfileType::Pnpm, PNPM_WORKSPACE);
        let mut alias = req("packages/core", "old", "npm:foo@^1.0.0");
        alias.upstream = "foo";
        assert_eq!(lock.lookup(&alias), resolved("1.2.0"));
        alias.upstream = "bar";
        assert!(matches!(
            lock.lookup(&alias),
            Err(UnknownReason::OtherSource(_))
        ));
    }

    #[test]
    fn pnpm_pre_workspace_lockfile_is_the_root_importer() {
        let lock = load(
            ".yaml",
            LockfileType::Pnpm,
            "lockfileVersion: 5.4\nspecifiers:\n  lodash: ^4.0.0\n  bare: ^1\ndependencies:\n  lodash: 4.17.20\npackages:\n  /lodash/4.17.20:\n    resolution: {integrity: sha512-x}\n",
        );
        assert_eq!(
            lock.lookup(&req(".", "lodash", "^4.0.0")),
            resolved("4.17.20")
        );
        // The separate specifiers map is the stale check for older files.
        assert_eq!(lock.lookup(&req(".", "lodash", "^5.0.0")), stale());
    }

    #[test]
    fn pnpm_edge_without_any_specifier_is_unknown() {
        let lock = load(
            ".yaml",
            LockfileType::Pnpm,
            "lockfileVersion: 5.4\ndependencies:\n  lodash: 4.17.20\n",
        );
        assert!(lock.lookup(&req(".", "lodash", "^4.0.0")).is_err());
    }

    #[test]
    fn pnpm_legacy_registry_aliases_and_peer_suffixes() {
        let v5 = load(
            ".yaml",
            LockfileType::Pnpm,
            r"lockfileVersion: 5.4
specifiers:
  old: npm:@scope/foo@^1
  bar: ^1
  path: ^1
  short: ^1
dependencies:
  old: /@scope/foo/1.2.0_react@17.0.2
  bar: 1.4.0_react@17.0.2
  path: /opt/path/1.2.0
  short: /short/1.2
packages:
  /@scope/foo/1.2.0_react@17.0.2:
    resolution: {integrity: sha512-x}
  /bar/1.4.0_react@17.0.2:
    resolution: {integrity: sha512-y}
",
        );
        let v6 = load(
            ".yaml",
            LockfileType::Pnpm,
            r"lockfileVersion: '6.0'
dependencies:
  old:
    specifier: npm:@scope/foo@^1
    version: /@scope/foo@1.2.0(react@17.0.2)
packages:
  /@scope/foo@1.2.0(react@17.0.2):
    resolution: {integrity: sha512-x}
",
        );
        let mut alias = req(".", "old", "npm:@scope/foo@^1");
        alias.upstream = "@scope/foo";
        assert_eq!(v5.lookup(&alias), resolved("1.2.0"));
        assert_eq!(v6.lookup(&alias), resolved("1.2.0"));
        assert_eq!(v5.lookup(&req(".", "bar", "^1")), resolved("1.4.0"));
        for path in ["path", "short"] {
            assert!(matches!(
                v5.lookup(&req(".", path, "^1")),
                Err(UnknownReason::OtherSource(_))
            ));
        }
        alias.upstream = "@scope/other";
        assert!(matches!(
            v6.lookup(&alias),
            Err(UnknownReason::OtherSource(_))
        ));
    }

    // The importer version names a package record; its resolution says where
    // the release came from.
    #[test]
    fn pnpm_package_records_carry_the_registry_evidence() {
        let lock = load(
            ".yaml",
            LockfileType::Pnpm,
            r"lockfileVersion: '9.0'
importers:
  .:
    dependencies:
      pub: {specifier: ^1, version: 1.0.0}
      far: {specifier: ^1, version: 1.0.0}
      git: {specifier: ^1, version: 1.0.0}
      sub: {specifier: ^1, version: 1.0.0}
      gone: {specifier: ^1, version: 1.0.0}
      peer: {specifier: ^1, version: 1.0.0(react@18.0.0)}
packages:
  pub@1.0.0:
    resolution: {integrity: sha512-a, tarball: https://registry.npmjs.org/pub/-/pub-1.0.0.tgz}
  far@1.0.0:
    resolution: {integrity: sha512-b, tarball: https://private.example/far/-/far-1.0.0.tgz}
  git@1.0.0:
    resolution: {type: git, repo: https://example.org/git.git, commit: abc}
  sub@1.0.0:
    resolution: {tarball: https://registry.npmjs.org/sub/-/sub-1.0.0.tgz, path: pkg}
  peer@1.0.0:
    resolution: {integrity: sha512-c}
snapshots:
  pub@1.0.0: {}
  far@1.0.0: {}
  git@1.0.0: {}
  sub@1.0.0: {}
  gone@1.0.0: {}
  peer@1.0.0(react@19.0.0): {}
",
        );
        assert_eq!(lock.lookup(&req(".", "pub", "^1")), resolved("1.0.0"));
        assert!(matches!(
            lock.lookup(&req(".", "far", "^1")),
            Err(UnknownReason::UnverifiedRegistry(_))
        ));
        for source in ["git", "sub"] {
            assert!(matches!(
                lock.lookup(&req(".", source, "^1")),
                Err(UnknownReason::OtherSource(_))
            ));
        }
        // No package record, and a snapshot for another peer instance.
        for dangling in ["gone", "peer"] {
            assert!(matches!(
                lock.lookup(&req(".", dangling, "^1")),
                Err(UnknownReason::UnreadableEntry(_))
            ));
        }

        // pnpm 7 marks a patched record and spells the hash as a suffix.
        let v5 = load(
            ".yaml",
            LockfileType::Pnpm,
            "lockfileVersion: 5.4\nspecifiers:\n  foo: ^1\ndependencies:\n  foo: 1.0.0_abcdef\npackages:\n  /foo/1.0.0_abcdef:\n    resolution: {integrity: sha512-x}\n    patched: true\n",
        );
        assert!(matches!(
            v5.lookup(&req(".", "foo", "^1")),
            Err(UnknownReason::OtherSource(_))
        ));

        // v5 records the specifier only in its separate map.
        let inline = load(
            ".yaml",
            LockfileType::Pnpm,
            "lockfileVersion: 5.4\ndependencies:\n  foo: {specifier: ^1, version: 1.0.0}\npackages:\n  /foo/1.0.0:\n    resolution: {integrity: sha512-x}\n",
        );
        assert!(inline.lookup(&req(".", "foo", "^1")).is_err());
    }

    // Records that are present but unusable prove nothing.
    #[test]
    fn pnpm_malformed_records_are_not_proof() {
        let lock = load(
            ".yaml",
            LockfileType::Pnpm,
            r"lockfileVersion: '9.0'
importers:
  .:
    specifiers:
      mixed: ^1
    dependencies:
      dup: {specifier: ^1, version: 1.0.0}
      mixed: 1.0.0
      nosnap: {specifier: ^1, version: 1.0.0}
      noint: {specifier: ^1, version: 1.0.0}
      priv: {specifier: ^1, version: 1.0.0}
    optionalDependencies:
      dup: {specifier: ^1, version: null}
packages:
  dup@1.0.0:
    resolution: {integrity: sha512-a}
  mixed@1.0.0:
    resolution: {integrity: sha512-a}
  nosnap@1.0.0:
    resolution: {integrity: sha512-a}
  noint@1.0.0:
    resolution: {integrity: null}
  priv@1.0.0:
    resolution: {integrity: sha512-a, registry: 'https://private.example/'}
snapshots:
  dup@1.0.0: {}
  mixed@1.0.0: {}
  nosnap@1.0.0: null
  noint@1.0.0: {}
  priv@1.0.0: {}
",
        );
        assert!(matches!(
            lock.lookup(&req(".", "dup", "^1")),
            Err(UnknownReason::UnreadableEntry(_))
        ));
        // v9 keeps the specifier inline; the v5 map does not stand in for it.
        assert!(matches!(
            lock.lookup(&req(".", "mixed", "^1")),
            Err(UnknownReason::UnsupportedResolution(_))
        ));
        for unusable in ["nosnap", "noint"] {
            assert!(matches!(
                lock.lookup(&req(".", unusable, "^1")),
                Err(UnknownReason::UnreadableEntry(_))
            ));
        }
        assert!(matches!(
            lock.lookup(&req(".", "priv", "^1")),
            Err(UnknownReason::UnverifiedRegistry(_))
        ));
        // A malformed importers field is not a pre-workspace lock.
        assert_lock_load_error(
            ".yaml",
            LockfileType::Pnpm,
            "lockfileVersion: '9.0'\nimporters: []\ndependencies:\n  foo: {specifier: ^1, version: 1.0.0}\n",
        );
    }

    // pnpm records a name only under the group whose declaration took effect:
    // optional over production over dev.
    #[test]
    fn pnpm_proves_the_edge_in_the_group_that_takes_effect() {
        let lock = load(
            ".yaml",
            LockfileType::Pnpm,
            r"lockfileVersion: '9.0'
importers:
  .:
    dependencies:
      foo: {specifier: ^1, version: 1.0.0}
    devDependencies:
      moved: {specifier: ^1, version: 1.0.0}
packages:
  foo@1.0.0:
    resolution: {integrity: sha512-a}
  moved@1.0.0:
    resolution: {integrity: sha512-b}
snapshots:
  foo@1.0.0: {}
  moved@1.0.0: {}
",
        );
        assert_eq!(
            lock.lookup(&req_in(".", "foo", "^1", Group::Prod, &[Group::Dev])),
            resolved("1.0.0")
        );
        assert!(matches!(
            lock.lookup(&req_in(".", "foo", "^1", Group::Dev, &[Group::Prod])),
            Err(UnknownReason::UnsupportedResolution(_))
        ));
        assert!(matches!(
            lock.lookup(&req_in(".", "moved", "^1", Group::Prod, &[])),
            Err(UnknownReason::Stale(_))
        ));
        // An optional declaration added since the install now wins.
        assert!(matches!(
            lock.lookup(&req_in(".", "foo", "^1", Group::Prod, &[Group::Optional])),
            Err(UnknownReason::UnsupportedResolution(_))
        ));
    }

    #[test]
    fn groups_split_at_the_top_level_only() {
        assert_eq!(
            split_groups("1.0.0(a@1(patch_hash=x))(b@2)"),
            Some(("1.0.0", vec!["a@1(patch_hash=x)", "b@2"]))
        );
        assert_eq!(split_groups("1.0.0"), Some(("1.0.0", vec![])));
        assert_eq!(split_groups("1.0.0(a"), None);
        assert_eq!(split_groups("1.0.0(a)x"), None);
    }
}
