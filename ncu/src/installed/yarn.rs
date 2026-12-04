//! `yarn.lock`, classic (v1) or berry (`__metadata`).

use check_updates_core::installed::UnknownReason;
use std::collections::HashMap;

use super::{
    Evidence, Identity, LockContext, Origin, Request, Resolution, consumer_missing, edge_missing,
    judge, unreadable_version,
};
use crate::specifier::split_package;

/// Neither format records which importer asked for which entry; both record
/// the descriptor (`<name>@<range>`) each entry resolves. A declaration
/// resolves through exactly one descriptor, so that is the one looked up -
/// trying several spellings could land on an entry that belongs to some other
/// edge.
///
/// Features that rewrite descriptors before lookup (`resolutions`, a non-npm
/// `defaultProtocol`) make every lookup unknown rather than approximate.
pub struct YarnLock {
    berry: bool,
    /// descriptor -> entry
    entries: HashMap<String, YarnEntry>,
    /// Berry workspace paths recorded as `<name>@workspace:<path>`.
    workspaces: Vec<String>,
}

#[derive(Debug, Clone, Default)]
struct YarnEntry {
    version: Option<String>,
    /// Berry `resolution:` locator, e.g. `foo@npm:1.2.3`.
    resolution: Option<String>,
    /// Classic `resolved` URL.
    resolved: Option<String>,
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

        let berry = content.lines().any(|l| l.starts_with("__metadata:"));
        let mut entries: HashMap<String, YarnEntry> = HashMap::new();
        let mut current: Vec<String> = Vec::new();
        let mut entry = YarnEntry::default();

        let mut flush = |current: &mut Vec<String>, entry: &mut YarnEntry| {
            for descriptor in current.drain(..) {
                entries.insert(descriptor, entry.clone());
            }
            *entry = YarnEntry::default();
        };

        for line in content.lines() {
            if line.trim().is_empty() || line.trim_start().starts_with('#') {
                continue;
            }
            let indented = line.starts_with(' ') || line.starts_with('\t');
            if !indented {
                flush(&mut current, &mut entry);
                let header = line.trim_end().trim_end_matches(':');
                if header == "__metadata" {
                    continue;
                }
                current = header
                    .split(", ")
                    .map(|d| d.trim().trim_matches('"').to_string())
                    .collect();
                continue;
            }
            // Only the entry's own two-space fields; nested maps are deeper.
            let depth = line.len() - line.trim_start().len();
            if depth != 2 {
                continue;
            }
            let field = line.trim();
            let (key, value) = match field.split_once(':') {
                Some((k, v)) if berry => (k.trim(), v.trim()),
                _ => match field.split_once(' ') {
                    Some((k, v)) => (k.trim(), v.trim()),
                    None => continue,
                },
            };
            let value = value.trim_matches('"').to_string();
            match key {
                "version" => entry.version = Some(value),
                "resolution" => entry.resolution = Some(value),
                "resolved" => entry.resolved = Some(value),
                _ => {}
            }
        }
        flush(&mut current, &mut entry);

        if berry && !entries.is_empty() && !entries.keys().any(|d| d.contains("@npm:")) {
            return Err(UnknownReason::UnsupportedResolution(
                "yarn.lock predates npm: descriptors, which ncu does not normalize".to_string(),
            ));
        }

        let workspaces = entries
            .keys()
            .filter_map(|d| split_package(d))
            .filter_map(|(_, range)| range.strip_prefix("workspace:"))
            .map(str::to_string)
            .collect();

        Ok(Self {
            berry,
            entries,
            workspaces,
        })
    }

    pub(super) fn lookup(&self, request: &Request<'_>) -> Resolution {
        if self.berry && !self.workspaces.iter().any(|w| w == request.importer) {
            return consumer_missing();
        }

        // Yarn builds the descriptor from the trimmed manifest value.
        let raw = request.raw_spec.trim();
        let has_protocol = raw
            .split_once(':')
            .is_some_and(|(p, _)| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric()));
        let descriptor = if self.berry && !has_protocol {
            format!("{}@npm:{raw}", request.local_key)
        } else {
            format!("{}@{raw}", request.local_key)
        };

        let Some(entry) = self.entries.get(&descriptor) else {
            return edge_missing();
        };

        let origin = if self.berry {
            let Some(resolution) = &entry.resolution else {
                return unreadable_version(format!("{descriptor} has no resolution"));
            };
            let Some((name, rest)) = split_package(resolution) else {
                return unreadable_version(resolution.clone());
            };
            match rest.strip_prefix("npm:") {
                Some(version) => Origin::Registry {
                    identity: Identity::Named(name),
                    version: Some(version),
                    evidence: Evidence::None,
                },
                None => Origin::Source(resolution.clone()),
            }
        } else {
            Origin::Registry {
                // A classic alias (`old@npm:foo@^1`) records no package name;
                // only the resolved tarball can say whose release it is.
                identity: if raw.starts_with("npm:") {
                    Identity::Unnamed
                } else {
                    Identity::Named(request.local_key)
                },
                version: entry.version.as_deref(),
                evidence: entry
                    .resolved
                    .as_deref()
                    .map_or(Evidence::None, Evidence::Tarball),
            }
        };
        judge(origin, request.upstream)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::tests::{load, load_with, req, resolved};
    use super::super::{LockContext, LockfileType, consumer_missing, edge_missing};
    use check_updates_core::installed::UnknownReason;

    #[test]
    fn yarn_classic_resolves_the_declarations_own_descriptor() {
        let lock = load(
            ".lock",
            LockfileType::Yarn,
            "# yarn lockfile v1\n\n\
foo@^1.0.0:\n  version \"1.2.0\"\n  resolved \"https://registry.yarnpkg.com/foo/-/foo-1.2.0.tgz\"\n\n\
foo@~1.9.0:\n  version \"1.9.5\"\n  resolved \"https://registry.yarnpkg.com/foo/-/foo-1.9.5.tgz\"\n",
        );
        // "Highest candidate" would say 1.9.5; the declaration resolves 1.2.0.
        assert_eq!(lock.lookup(&req(".", "foo", "^1.0.0")), resolved("1.2.0"));
        assert_eq!(lock.lookup(&req(".", "foo", "^2.0.0")), edge_missing());
    }

    #[test]
    fn yarn_classic_alias_needs_the_upstream_tarball() {
        let lock = load(
            ".lock",
            LockfileType::Yarn,
            "# yarn lockfile v1\n\n\
\"old@npm:foo@^1\":\n  version \"1.2.0\"\n  resolved \"https://registry.yarnpkg.com/foo/-/foo-1.2.0.tgz#abc\"\n\n\
\"bare@npm:foo@^1\":\n  version \"1.2.0\"\n\n\
\"other@npm:foo@^1\":\n  version \"1.2.0\"\n  resolved \"https://registry.yarnpkg.com/bar/-/bar-1.2.0.tgz\"\n",
        );
        let alias = |key| {
            let mut request = req(".", key, "npm:foo@^1");
            request.upstream = "foo";
            request
        };
        assert_eq!(lock.lookup(&alias("old")), resolved("1.2.0"));
        assert!(matches!(
            lock.lookup(&alias("bare")),
            Err(UnknownReason::UnclearOwnership(_))
        ));
        assert!(matches!(
            lock.lookup(&alias("other")),
            Err(UnknownReason::OtherSource(_))
        ));
    }

    #[test]
    fn yarn_berry_uses_one_npm_descriptor_and_checks_the_locator() {
        let lock = load(
            ".lock",
            LockfileType::Yarn,
            "__metadata:\n  version: 8\n\n\
\"app@workspace:.\":\n  version: 0.0.0-use.local\n  resolution: \"app@workspace:.\"\n\n\
\"a@workspace:packages/a\":\n  version: 0.0.0-use.local\n  resolution: \"a@workspace:packages/a\"\n\n\
\"foo@npm:^1.0.0\":\n  version: 1.4.0\n  resolution: \"foo@npm:1.4.0\"\n  dependencies:\n    bar: \"npm:^2\"\n\n\
\"g@npm:^1.0.0\":\n  version: 1.0.0\n  resolution: \"g@https://example.com/g.tgz\"\n",
        );
        assert_eq!(
            lock.lookup(&req("packages/a", "foo", "^1.0.0")),
            resolved("1.4.0")
        );
        assert!(matches!(
            lock.lookup(&req(".", "g", "^1.0.0")),
            Err(UnknownReason::OtherSource(_))
        ));
        assert_eq!(
            lock.lookup(&req("packages/z", "foo", "^1.0.0")),
            consumer_missing()
        );
    }

    #[test]
    fn yarn_resolutions_and_default_protocol_make_everything_unknown() {
        let body = "foo@^1.0.0:\n  version \"1.2.0\"\n";
        let ctx = LockContext {
            yarn_resolutions: true,
            ..Default::default()
        };
        let lock = load_with(".lock", LockfileType::Yarn, body, &ctx);
        assert!(matches!(
            lock.lookup(&req(".", "foo", "^1.0.0")),
            Err(UnknownReason::Redirected(_))
        ));

        let ctx = LockContext {
            yarn_default_protocol: Some("patch:".to_string()),
            ..Default::default()
        };
        let lock = load_with(".lock", LockfileType::Yarn, body, &ctx);
        assert!(matches!(
            lock.lookup(&req(".", "foo", "^1.0.0")),
            Err(UnknownReason::Redirected(_))
        ));
    }
}
