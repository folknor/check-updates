//! Which registry the governing project's package manager would ask.

use std::path::Path;

use super::files::DirFacts;
use super::npmrc::Value;

/// What one registry selector says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Selector {
    Public,
    Private,
    /// Set, but to something the project files alone cannot resolve (an
    /// environment reference, a list): the packages it selects for have an
    /// ambiguous registry, while other selectors still answer for theirs.
    Unknown,
}

impl Selector {
    fn of(public: bool) -> Self {
        if public { Self::Public } else { Self::Private }
    }
}

/// Registry selectors from the governing project's package manager config.
#[derive(Debug, Clone, Default)]
pub struct RegistryConfig {
    default: Option<Selector>,
    scopes: std::collections::HashMap<String, Selector>,
    uncertain: bool,
    pub(super) yarn_redirects_bare_ranges: bool,
}

pub(super) fn declared_manager(manifest: Option<&serde_json::Value>) -> Option<&str> {
    manifest
        .and_then(|manifest| manifest.get("packageManager")?.as_str())
        .and_then(|manager| manager.split_once('@').map(|(name, _)| name))
}

impl RegistryConfig {
    /// Every package's registry is ambiguous.
    pub(super) fn uncertain() -> Self {
        Self {
            uncertain: true,
            ..Self::default()
        }
    }

    /// The selectors beside one manifest, read outside any detector run.
    pub(crate) fn for_manifest(path: &Path) -> Self {
        let root = path.parent().unwrap_or_else(|| Path::new("."));
        Self::read(&DirFacts::new(root), None)
    }

    /// A manager conflict leaves the lock unusable, but a selector on
    /// which the candidates agree still identifies the registry.
    pub(super) fn for_root(root: &DirFacts) -> Self {
        let managers = root.managers();
        if managers.conflict.is_none() {
            return Self::read(root, managers.registry_manager());
        }
        let mut configs = managers
            .candidates
            .iter()
            .map(|manager| Self::read(root, Some(super::manager::kind_name(manager.lock_kind()))));
        let mut config = configs.next().unwrap_or_else(Self::uncertain);
        for other in configs {
            config.reconcile(&other);
        }
        config
    }

    /// The selectors at `root` that `manager` reads; with no manager known,
    /// every manager's, a private one winning.
    pub(super) fn read(root: &DirFacts, manager: Option<&str>) -> Self {
        let mut config = Self::default();
        if let Err(()) = config.read_selectors(root, manager) {
            config.uncertain = true;
        }
        config
    }

    fn read_selectors(&mut self, root: &DirFacts, manager: Option<&str>) -> Result<(), ()> {
        // These are project selectors. User/global config and installer flags
        // can differ from the historical invocation and are not reconstructed.
        // An integrity hash identifies bytes, not their registry. With no
        // origin in the lock we use the project selectors, so the result
        // stays reproducible across machines checking the same checkout.
        let npmrc = root.npmrc().as_ref().map_err(|_| ())?;
        if npmrc.has_unresolved_key() {
            // Any key, `registry` included, may be hiding behind it.
            return Err(());
        }
        for key in npmrc.keys() {
            let selector = match npmrc.get(key) {
                Some(Value::Scalar(value)) => Selector::of(is_public_registry(&value)),
                Some(Value::NonScalar | Value::Unresolved) => Selector::Unknown,
                None => continue,
            };
            if key == "registry" {
                self.default = Some(selector);
            } else if let Some(scope) = key
                .strip_prefix('@')
                .and_then(|key| key.strip_suffix(":registry"))
            {
                self.scopes.insert(scope.to_string(), selector);
            }
        }
        let npmrc_default = self.default;
        let npmrc_scopes = self.scopes.clone();
        if matches!(manager, None | Some("pnpm")) {
            let pnpm = root.pnpm();
            if pnpm.error.is_some() {
                return Err(());
            }
            if let Some(registry) = pnpm.get("registry") {
                self.default = Some(Selector::of(
                    registry.as_str().is_some_and(is_public_registry),
                ));
            }
            if let Some(registries) = pnpm.get("registries") {
                for (scope, registry) in registries.as_mapping().ok_or(())? {
                    let scope = scope.as_str().ok_or(())?;
                    let Some(scope) = scope.strip_prefix('@') else {
                        // The structured URL-to-pattern form cannot be
                        // reduced to the scope selectors used here.
                        return Err(());
                    };
                    self.scopes.insert(
                        scope.to_string(),
                        Selector::of(registry.as_str().is_some_and(is_public_registry)),
                    );
                }
            }
        }
        if matches!(manager, None | Some("yarn"))
            && let Some(content) = root.yarnrc().as_ref().map_err(|_| ())?
        {
            for (key, value) in content
                .lines()
                .filter_map(|line| line.trim().split_once(char::is_whitespace))
            {
                if matches!(key, "registry" | "--registry" | "--install.registry") {
                    self.default = Some(Selector::of(is_public_registry(
                        value.trim().trim_matches(['"', '\'']),
                    )));
                }
            }
        }
        if matches!(manager, None | Some("yarn"))
            && let Some(config) = root.yarnrc_yml().as_ref().map_err(|_| ())?
        {
            if let Some(value) = config.get("npmRegistryServer") {
                self.default = Some(Selector::of(value.as_str().is_some_and(is_public_registry)));
            }
            if let Some(scopes) = config.get("npmScopes") {
                for (scope, settings) in scopes.as_mapping().ok_or(())? {
                    if let Some(value) = settings.get("npmRegistryServer") {
                        self.scopes.insert(
                            scope.as_str().ok_or(())?.to_string(),
                            Selector::of(value.as_str().is_some_and(is_public_registry)),
                        );
                    }
                }
            }
        }
        if matches!(manager, None | Some("bun"))
            && let Some(config) = root.bunfig().as_ref().map_err(|_| ())?
            && let Some(install) = config.get("install")
        {
            if let Some(registry) = install.get("registry") {
                self.default = Some(Selector::of(bun_registry_is_public(registry)));
            }
            if let Some(scopes) = install.get("scopes") {
                for (scope, registry) in scopes.as_table().ok_or(())? {
                    self.scopes.insert(
                        scope.trim_start_matches('@').to_string(),
                        Selector::of(bun_registry_is_public(registry)),
                    );
                }
            }
        }
        if manager.is_none() {
            if let Some(selector @ (Selector::Private | Selector::Unknown)) = npmrc_default {
                self.default = Some(selector);
            }
            self.scopes.extend(
                npmrc_scopes
                    .into_iter()
                    .filter(|(_, selector)| *selector != Selector::Public),
            );
        }
        Ok(())
    }

    /// Fold in the selectors another context of the same manifest would use:
    /// a package whose registry the two would choose differently has an
    /// ambiguous one.
    pub(super) fn reconcile(&mut self, other: &Self) {
        self.uncertain |= other.uncertain;
        self.yarn_redirects_bare_ranges |= other.yarn_redirects_bare_ranges;
        let effective = |config: &Self, scope: &str| {
            config
                .scopes
                .get(scope)
                .copied()
                .or(config.default)
                .unwrap_or(Selector::Public)
        };
        let scopes: Vec<String> = self
            .scopes
            .keys()
            .chain(other.scopes.keys())
            .cloned()
            .collect();
        let mut reconciled = std::collections::HashMap::new();
        for scope in scopes {
            let (mine, theirs) = (effective(self, &scope), effective(other, &scope));
            let selector = if mine == theirs {
                mine
            } else {
                Selector::Unknown
            };
            reconciled.insert(scope, selector);
        }
        let default = |config: &Self| config.default.unwrap_or(Selector::Public);
        if default(self) != default(other) {
            self.default = Some(Selector::Unknown);
        }
        self.scopes = reconciled;
    }

    pub fn source(&self, name: &str) -> check_updates_core::types::Source {
        self.source_for_declaration(name, false)
    }

    pub(crate) fn source_for_declaration(
        &self,
        name: &str,
        explicit_npm: bool,
    ) -> check_updates_core::types::Source {
        use check_updates_core::types::Source;
        if self.uncertain || (self.yarn_redirects_bare_ranges && !explicit_npm) {
            return Source::AmbiguousRegistry;
        }
        let scoped = name
            .strip_prefix('@')
            .and_then(|name| name.split_once('/'))
            .and_then(|(scope, _)| self.scopes.get(scope))
            .copied();
        match scoped.or(self.default) {
            None | Some(Selector::Public) => Source::Npm,
            Some(Selector::Private) => Source::AlternateRegistry,
            Some(Selector::Unknown) => Source::AmbiguousRegistry,
        }
    }
}

fn bun_registry_is_public(registry: &toml::Value) -> bool {
    registry
        .as_str()
        .or_else(|| registry.get("url")?.as_str())
        .is_some_and(is_public_registry)
}

fn is_public_registry(value: &str) -> bool {
    url::Url::parse(value).is_ok_and(|url| {
        crate::npm::is_public_registry_host(&url)
            && url.path() == "/"
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    })
}
