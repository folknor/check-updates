//! Which registry the governing project's package manager would ask.

use std::path::Path;

use crate::parsers::LockfileType;

use super::LockfileState;
use super::files::DirFacts;

/// Registry selectors from the governing project's package manager config.
#[derive(Debug, Clone, Default)]
pub struct RegistryConfig {
    default: Option<bool>,
    scopes: std::collections::HashMap<String, bool>,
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
        Self::read(&DirFacts::new(root), None, &LockfileState::Unlocked(Ok(())))
    }

    pub(super) fn read(
        root: &DirFacts,
        manifest: Option<&serde_json::Value>,
        lockfile: &LockfileState,
    ) -> Self {
        let manager = declared_manager(manifest).or(match lockfile {
            LockfileState::Found { kind, .. } => Some(match kind {
                LockfileType::Npm => "npm",
                LockfileType::Pnpm => "pnpm",
                LockfileType::Yarn => "yarn",
                LockfileType::Bun => "bun",
            }),
            _ => None,
        });
        let mut config = Self::default();
        if let Err(()) = config.read_selectors(root, manager) {
            config.uncertain = true;
        }
        config
    }

    fn read_selectors(&mut self, root: &DirFacts, manager: Option<&str>) -> Result<(), ()> {
        // These are project selectors. User/global config and installer flags
        // can differ from the historical invocation and are not reconstructed.
        let npmrc = root.npmrc().as_ref().map_err(|_| ())?;
        for (key, value) in &npmrc.entries {
            let value = value
                .split(['#', ';'])
                .next()
                .unwrap_or_default()
                .trim()
                .trim_matches(['"', '\'']);
            if key == "registry" {
                self.default = Some(is_public_registry(value));
            } else if let Some(scope) = key
                .strip_prefix('@')
                .and_then(|key| key.strip_suffix(":registry"))
            {
                self.scopes
                    .insert(scope.to_string(), is_public_registry(value));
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
                self.default = Some(registry.as_str().is_some_and(is_public_registry));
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
                        registry.as_str().is_some_and(is_public_registry),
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
                    self.default = Some(is_public_registry(value.trim().trim_matches(['"', '\''])));
                }
            }
        }
        if matches!(manager, None | Some("yarn"))
            && let Some(config) = root.yarnrc_yml().as_ref().map_err(|_| ())?
        {
            if let Some(value) = config.get("npmRegistryServer") {
                self.default = Some(value.as_str().is_some_and(is_public_registry));
            }
            if let Some(scopes) = config.get("npmScopes") {
                for (scope, settings) in scopes.as_mapping().ok_or(())? {
                    if let Some(value) = settings.get("npmRegistryServer") {
                        self.scopes.insert(
                            scope.as_str().ok_or(())?.to_string(),
                            value.as_str().is_some_and(is_public_registry),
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
                self.default = Some(bun_registry_is_public(registry));
            }
            if let Some(scopes) = install.get("scopes") {
                for (scope, registry) in scopes.as_table().ok_or(())? {
                    self.scopes.insert(
                        scope.trim_start_matches('@').to_string(),
                        bun_registry_is_public(registry),
                    );
                }
            }
        }
        if manager.is_none() {
            if npmrc_default == Some(false) {
                self.default = Some(false);
            }
            self.scopes
                .extend(npmrc_scopes.into_iter().filter(|(_, public)| !public));
        }
        Ok(())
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
        if scoped.or(self.default).unwrap_or(true) {
            Source::Npm
        } else {
            Source::AlternateRegistry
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
    reqwest::Url::parse(value).is_ok_and(|url| {
        crate::npm::is_public_registry_host(&url)
            && url.path() == "/"
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    })
}
