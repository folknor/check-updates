//! `pnpm-lock.yaml`.

use anyhow::Result;
use check_updates_core::installed::UnknownReason;
use std::collections::HashMap;

use super::{
    Evidence, Identity, Origin, Request, Resolution, consumer_missing, edge_missing,
    is_npm_release, is_source, judge, stale, unreadable_version,
};
use crate::specifier::split_package;

/// `importers[k]` records every declared edge of importer `k` with the version
/// it resolved to, which is exactly the question asked. Pre-workspace lock
/// files keep the root's edges at the top level instead, which is read as
/// importer `"."`. The importer version alone does not identify which registry
/// served it. Project registry selectors supply that evidence for pnpm;
/// package-level tarball metadata is not interpreted here.
pub struct PnpmLock {
    importers: HashMap<String, HashMap<String, PnpmEdge>>,
    legacy_paths: bool,
}

struct PnpmEdge {
    /// Newer formats store this inline; v5 stores it in a separate map.
    specifier: Option<String>,
    version: String,
}

impl PnpmLock {
    const FIELDS: [&'static str; 3] = ["dependencies", "devDependencies", "optionalDependencies"];

    pub(super) fn parse(content: &str) -> Result<Self> {
        let parsed: serde_yaml::Value = serde_yaml::from_str(content)?;
        let mut importers = HashMap::new();

        match parsed.get("importers").and_then(|v| v.as_mapping()) {
            Some(map) => {
                for (key, importer) in map {
                    if let Some(key) = key.as_str() {
                        importers.insert(key.to_string(), Self::edges(importer));
                    }
                }
            }
            None => {
                importers.insert(".".to_string(), Self::edges(&parsed));
            }
        }
        let legacy_paths = match parsed.get("lockfileVersion") {
            Some(serde_yaml::Value::Number(version)) => {
                matches!(version.to_string().split('.').next(), Some("5" | "6"))
            }
            Some(serde_yaml::Value::String(version)) => {
                matches!(version.split('.').next(), Some("5" | "6"))
            }
            _ => false,
        };
        Ok(Self {
            importers,
            legacy_paths,
        })
    }

    fn edges(importer: &serde_yaml::Value) -> HashMap<String, PnpmEdge> {
        let mut edges = HashMap::new();
        // In v5 the declared specifiers live in a separate map beside the
        // edges rather than inline in each one.
        let specifiers = importer.get("specifiers").and_then(|v| v.as_mapping());
        for field in Self::FIELDS {
            let Some(map) = importer.get(field).and_then(|v| v.as_mapping()) else {
                continue;
            };
            for (name, entry) in map {
                let Some(name) = name.as_str() else { continue };
                // v6/v9: { specifier, version }; v5: a bare version string.
                let version = entry
                    .get("version")
                    .and_then(|v| v.as_str())
                    .or_else(|| entry.as_str());
                if let Some(version) = version {
                    let specifier = entry
                        .get("specifier")
                        .and_then(|v| v.as_str())
                        .or_else(|| {
                            specifiers?
                                .get(serde_yaml::Value::from(name))
                                .and_then(|v| v.as_str())
                        })
                        .map(str::to_string);
                    edges.insert(
                        name.to_string(),
                        PnpmEdge {
                            specifier,
                            version: version.to_string(),
                        },
                    );
                }
            }
        }
        edges
    }

    pub(super) fn lookup(&self, request: &Request<'_>) -> Resolution {
        let Some(edges) = self.importers.get(request.importer) else {
            return consumer_missing();
        };
        let Some(edge) = edges.get(request.local_key) else {
            return edge_missing();
        };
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
        let Some(origin) = self.origin(&edge.version, request) else {
            return unreadable_version(edge.version.clone());
        };
        judge(origin, request.upstream)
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
            identity: Identity::Named(name),
            version: Some(version),
            evidence: Evidence::None,
        };
        if let Some((raw, _)) = &groups
            && let Some(path) = raw.strip_prefix('/')
            && self.legacy_paths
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
        if self.legacy_paths {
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
    use super::super::tests::{load, req, resolved};
    use super::super::{LockfileType, consumer_missing, edge_missing, stale};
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
  marked@18.2.0: {}
  marked@17.0.0: {}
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
        assert_eq!(lock.lookup(&req(".", "biome", "^2.6.7")), resolved("2.6.7"));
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
            "lockfileVersion: 5.4\nspecifiers:\n  lodash: ^4.0.0\n  bare: ^1\ndependencies:\n  lodash: 4.17.20\n",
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
