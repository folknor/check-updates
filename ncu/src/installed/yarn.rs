//! `yarn.lock`. Berry (`__metadata`) is read; classic (v1) answers nothing.

use check_updates_core::installed::UnknownReason;
use std::collections::HashMap;

use super::{
    LockContext, NPM_PRECEDENCE, Origin, Request, Resolution, consumer_missing, edge_missing,
    judge, stale, unreadable_version,
};
use crate::specifier::split_package;

/// Berry records each workspace as an entry (`<name>@workspace:<path>`) whose
/// `dependencies` map holds the descriptor range every declaration of that
/// workspace took effect with: yarn folds optional declarations into the
/// production ones, overlays dev, and records the result without the group.
/// That map proves the importer and the edge; the entry keyed by
/// `<key>@<range>` is what the descriptor resolved to.
///
/// Because the group is not recorded, a declaration moved between groups
/// with the same range is not seen as stale. Berry resolves a descriptor
/// without regard to its group, so the move cannot change the release.
///
/// Classic records only descriptors, never which project asked for them. A
/// descriptor maps to one entry for the whole lock, so a member whose
/// declaration changed since the last install, to a range another member or
/// a transitive dependency happens to use, would be answered with that other
/// edge's resolution. Nothing in a classic lock tells the two apart, so it
/// answers nothing.
///
/// Features that rewrite descriptors before lookup (`resolutions`, a non-npm
/// `defaultProtocol`) make every lookup unknown rather than approximate.
pub struct YarnLock {
    /// descriptor -> entry
    entries: HashMap<String, YarnEntry>,
    /// Workspace path -> local key -> recorded descriptor range; `None` when
    /// entries disagree about the workspace at that path.
    workspaces: HashMap<String, Option<HashMap<String, String>>>,
}

#[derive(Debug, Clone, serde::Deserialize)]
struct YarnEntry {
    /// The `resolution:` locator, e.g. `foo@npm:1.2.3`.
    resolution: Option<String>,
    /// The entry's own `dependencies:` map.
    #[serde(default)]
    dependencies: HashMap<String, String>,
}

impl YarnLock {
    pub(super) fn parse(content: &str, context: &LockContext) -> Result<Self, UnknownReason> {
        if context.yarn_resolutions {
            return Err(UnknownReason::Redirected(
                "the root package.json declares yarn `resolutions`, which ncu does not model"
                    .to_string(),
            ));
        }
        if let Some(error) = &context.yarn_config_error {
            return Err(UnknownReason::UnclearOwnership(error.clone()));
        }
        if let Some(protocol) = &context.yarn_default_protocol {
            return Err(UnknownReason::Redirected(format!(
                ".yarnrc.yml sets defaultProtocol {protocol:?}, which ncu does not model"
            )));
        }
        if !content.lines().any(|l| l.starts_with("__metadata:")) {
            return Err(UnknownReason::UnsupportedResolution(
                "a yarn classic lock does not record which project declared each range, so it cannot prove this declaration resolved to its entry"
                    .to_string(),
            ));
        }

        // Berry SYML uses YAML escaping and explicit mapping keys for
        // long descriptor lists. Split descriptors only after decoding the
        // whole key, with Yarn's optional spaces on either side of a comma.
        let records: HashMap<String, YarnEntry> = serde_yaml::from_str(content)
            .map_err(|error| UnknownReason::UnreadableLock(format!("yarn.lock: {error}")))?;
        let mut entries = HashMap::new();
        for (header, entry) in records {
            if header == "__metadata" {
                continue;
            }
            for descriptor in header.split(',') {
                let key = descriptor.trim_matches(' ').to_string();
                if entries.insert(key.clone(), entry.clone()).is_some() {
                    return Err(UnknownReason::Ambiguous(format!(
                        "yarn.lock repeats descriptor {key:?}"
                    )));
                }
            }
        }

        if !entries.is_empty() && !entries.keys().any(|d| d.contains("@npm:")) {
            return Err(UnknownReason::UnsupportedResolution(
                "yarn.lock predates npm: descriptors, which ncu does not normalize".to_string(),
            ));
        }

        // A workspace is the entry whose own locator is
        // `<name>@workspace:<path>`; a descriptor of that shape resolving
        // elsewhere names no workspace. A path two entries claim is unclear.
        // One locator listed under several descriptor keys is one claim.
        type Claim<'a> = (&'a str, &'a HashMap<String, String>);
        let mut claims: HashMap<&str, Option<Claim<'_>>> = HashMap::new();
        for entry in entries.values() {
            let Some(locator) = entry.resolution.as_deref() else {
                continue;
            };
            let Some(path) =
                split_package(locator).and_then(|(_, range)| range.strip_prefix("workspace:"))
            else {
                continue;
            };
            let claim = (locator, &entry.dependencies);
            claims
                .entry(path)
                .and_modify(|claimed| {
                    if *claimed != Some(claim) {
                        *claimed = None;
                    }
                })
                .or_insert(Some(claim));
        }
        let workspaces = claims
            .into_iter()
            .map(|(path, claim)| (path.to_string(), claim.map(|(_, deps)| deps.clone())))
            .collect();

        Ok(Self {
            entries,
            workspaces,
        })
    }

    pub(super) fn lookup(&self, request: &Request<'_>) -> Resolution {
        request.check_effective(NPM_PRECEDENCE)?;
        let edges = match self.workspaces.get(request.importer) {
            None => return consumer_missing(),
            Some(None) => {
                return Err(UnknownReason::UnclearOwnership(
                    "the lock file records more than one workspace at this path".to_string(),
                ));
            }
            Some(Some(edges)) => edges,
        };
        let Some(recorded) = edges.get(request.local_key) else {
            return edge_missing();
        };
        // Yarn builds the descriptor from the trimmed manifest value, adding
        // `npm:` to a range without a protocol. A value it did not normalize
        // is compared as written.
        let raw = request.raw_spec.trim();
        let has_protocol = raw
            .split_once(':')
            .is_some_and(|(p, _)| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric()));
        let same = recorded == raw || (!has_protocol && recorded.strip_prefix("npm:") == Some(raw));
        if !same {
            return stale();
        }

        let key = request.local_key;
        let descriptor = format!("{key}@{recorded}");
        // Berry's plugin-compat reduces these dependencies before resolving
        // them. Its plain entry may point at a different release from the
        // persisted patch. Reproduce structUtils.makeRange's source escaping
        // and require the effective descriptor for this exact workspace edge.
        let descriptor = if matches!(key, "typescript" | "resolve" | "fsevents") {
            let source = descriptor
                .replace('%', "%25")
                .replace(':', "%3A")
                .replace('#', "%23");
            format!("{key}@patch:{source}#optional!builtin<compat/{key}>")
        } else {
            descriptor
        };
        let Some(entry) = self.entries.get(&descriptor) else {
            return Err(UnknownReason::UnreadableEntry(format!(
                "the lock file records the edge {descriptor:?} but no entry for it"
            )));
        };
        let Some(resolution) = &entry.resolution else {
            return unreadable_version(format!("{descriptor} has no resolution"));
        };
        let Some((name, rest)) = split_package(resolution) else {
            return unreadable_version(resolution.clone());
        };
        let origin = match rest.strip_prefix("npm:") {
            Some(version) => Origin::Registry {
                name,
                version: Some(version),
                evidence: super::Evidence::None,
            },
            None => Origin::Source(resolution.clone()),
        };
        judge(origin, request.upstream)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::tests::{load, load_with, req, req_in, resolved};
    use super::super::{Group, LockContext, LockfileType, consumer_missing, edge_missing, stale};
    use check_updates_core::installed::UnknownReason;

    const BERRY: &str = "__metadata:\n  version: 8\n\n\
\"app@workspace:.\":\n  version: 0.0.0-use.local\n  resolution: \"app@workspace:.\"\n  dependencies:\n    foo: \"npm:^2.0.0\"\n    g: \"npm:^1.0.0\"\n    old: \"npm:bar@^1\"\n  languageName: unknown\n  linkType: soft\n\n\
\"a@workspace:packages/a\":\n  version: 0.0.0-use.local\n  resolution: \"a@workspace:packages/a\"\n  dependencies:\n    foo: \"npm:^1.0.0\"\n  peerDependencies:\n    peer: \"npm:^1.0.0\"\n  languageName: unknown\n  linkType: soft\n\n\
\"foo@npm:^1.0.0\":\n  version: 1.4.0\n  resolution: \"foo@npm:1.4.0\"\n  dependencies:\n    bar: \"npm:^2\"\n\n\
\"foo@npm:^2.0.0\":\n  version: 2.1.0\n  resolution: \"foo@npm:2.1.0\"\n\n\
\"old@npm:bar@^1\":\n  version: 1.0.0\n  resolution: \"bar@npm:1.0.0\"\n\n\
\"g@npm:^1.0.0\":\n  version: 1.0.0\n  resolution: \"g@https://example.com/g.tgz\"\n";

    #[test]
    fn yarn_berry_decodes_explicit_keys_combined_descriptors_and_escapes() {
        let content = format!(
            r#"__metadata:
  version: 8
? "app@workspace:."
:
  resolution: "app@workspace:."
  dependencies:
    foo: "npm:\u005e1"
? "foo@npm:{},foo@npm:^1  ,   foo@npm:~1.4"
:
  resolution: "foo@npm:1.4.0"
"#,
            "1".repeat(1024)
        );
        let lock = load(".lock", LockfileType::Yarn, &content);
        assert_eq!(lock.lookup(&req(".", "foo", "^1")), resolved("1.4.0"));
    }

    #[test]
    fn yarn_berry_uses_the_compat_patch_for_the_exact_range() {
        for key in ["typescript", "resolve", "fsevents"] {
            let content = format!(
                r#"__metadata:
  version: 8
"app@workspace:.":
  resolution: "app@workspace:."
  dependencies:
    {key}: "npm:^1"
"{key}@npm:^1":
  resolution: "{key}@npm:1.9.0"
"{key}@patch:{key}@npm%3A^2#optional!builtin<compat/{key}>":
  resolution: "{key}@patch:{key}@npm%3A2.0.0#optional!builtin<compat/{key}>::version=2.0.0"
"#
            );
            let request = req(".", key, "^1");
            let lock = load(".lock", LockfileType::Yarn, &content);
            assert!(matches!(
                lock.lookup(&request),
                Err(UnknownReason::UnreadableEntry(_))
            ));
            let content = content.replace("^2", "^1").replace("2.0.0", "1.0.0");
            let lock = load(".lock", LockfileType::Yarn, &content);
            assert!(matches!(
                lock.lookup(&request),
                Err(UnknownReason::OtherSource(_))
            ));
        }
    }

    #[test]
    fn yarn_berry_proves_the_workspace_edge_and_checks_the_locator() {
        let lock = load(".lock", LockfileType::Yarn, BERRY);
        assert_eq!(
            lock.lookup(&req("packages/a", "foo", "^1.0.0")),
            resolved("1.4.0")
        );
        assert_eq!(lock.lookup(&req(".", "foo", "^2.0.0")), resolved("2.1.0"));
        assert!(matches!(
            lock.lookup(&req(".", "g", "^1.0.0")),
            Err(UnknownReason::OtherSource(_))
        ));
        let mut alias = req(".", "old", "npm:bar@^1");
        alias.upstream = "bar";
        assert_eq!(lock.lookup(&alias), resolved("1.0.0"));
        assert_eq!(
            lock.lookup(&req("packages/z", "foo", "^1.0.0")),
            consumer_missing()
        );
        // A peer range and a transitive edge are not the workspace's own.
        assert_eq!(
            lock.lookup(&req("packages/a", "peer", "^1.0.0")),
            edge_missing()
        );
        assert_eq!(lock.lookup(&req("packages/a", "bar", "^2")), edge_missing());
    }

    // The root moved to `^1.0.0`, a range packages/a resolves: the shared
    // descriptor entry is packages/a's edge, not the root's.
    #[test]
    fn yarn_berry_does_not_borrow_another_workspaces_descriptor() {
        let lock = load(".lock", LockfileType::Yarn, BERRY);
        assert_eq!(lock.lookup(&req(".", "foo", "^1.0.0")), stale());
    }

    // A workspace is named by its locator, not by a descriptor's shape.
    #[test]
    fn yarn_berry_workspaces_come_from_their_own_locator() {
        let lock = load(
            ".lock",
            LockfileType::Yarn,
            "__metadata:\n  version: 8\n\n\
\"a@workspace:packages/a\":\n  version: 0.0.0-use.local\n  resolution: \"b@workspace:packages/b\"\n  dependencies:\n    foo: \"npm:^1.0.0\"\n\n\
\"c@workspace:packages/c\":\n  version: 0.0.0-use.local\n  resolution: \"c@workspace:packages/c\"\n  dependencies:\n    foo: \"npm:^1.0.0\"\n\n\
\"d@workspace:packages/c\":\n  version: 0.0.0-use.local\n  resolution: \"d@workspace:packages/c\"\n  dependencies:\n    foo: \"npm:^1.0.0\"\n\n\
\"foo@npm:^1.0.0\":\n  version: 1.4.0\n  resolution: \"foo@npm:1.4.0\"\n",
        );
        assert_eq!(
            lock.lookup(&req("packages/a", "foo", "^1.0.0")),
            consumer_missing()
        );
        assert!(matches!(
            lock.lookup(&req("packages/c", "foo", "^1.0.0")),
            Err(UnknownReason::UnclearOwnership(_))
        ));
    }

    // Yarn overlays dev over the production declaration.
    #[test]
    fn yarn_berry_answers_only_the_declaration_that_takes_effect() {
        let lock = load(".lock", LockfileType::Yarn, BERRY);
        assert!(matches!(
            lock.lookup(&req_in(".", "foo", "^2.0.0", Group::Prod, &[Group::Dev])),
            Err(UnknownReason::UnsupportedResolution(_))
        ));
        assert_eq!(
            lock.lookup(&req_in(".", "foo", "^2.0.0", Group::Dev, &[Group::Prod])),
            resolved("2.1.0")
        );
    }

    #[test]
    fn yarn_classic_answers_nothing() {
        let lock = load(
            ".lock",
            LockfileType::Yarn,
            "# yarn lockfile v1\n\n\
foo@^1.0.0:\n  version \"1.2.0\"\n  resolved \"https://registry.yarnpkg.com/foo/-/foo-1.2.0.tgz\"\n",
        );
        assert!(matches!(
            lock.lookup(&req(".", "foo", "^1.0.0")),
            Err(UnknownReason::UnsupportedResolution(_))
        ));
    }

    #[test]
    fn yarn_resolutions_and_default_protocol_make_everything_unknown() {
        let ctx = LockContext {
            yarn_resolutions: true,
            ..Default::default()
        };
        let lock = load_with(".lock", LockfileType::Yarn, BERRY, &ctx);
        assert!(matches!(
            lock.lookup(&req(".", "foo", "^2.0.0")),
            Err(UnknownReason::Redirected(_))
        ));

        let ctx = LockContext {
            yarn_default_protocol: Some("patch:".to_string()),
            ..Default::default()
        };
        let lock = load_with(".lock", LockfileType::Yarn, BERRY, &ctx);
        assert!(matches!(
            lock.lookup(&req(".", "foo", "^2.0.0")),
            Err(UnknownReason::Redirected(_))
        ));
    }
}
