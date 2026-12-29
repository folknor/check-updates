//! Cargo configuration: discovering `.cargo/config` files and their
//! includes, and resolving registry aliases against them.
//!
//! The include reader also serves `[install]` root discovery in global mode;
//! the workspace view serves `[patch]` detection and registry resolution.
//!
//! Source replacement (`[source]`) is deliberately not consulted: Cargo
//! requires a replacement to be equivalent, ccu queries the original index,
//! and Cargo.lock records the original source identity.

use crate::registry::RegistryUnavailable;
use crate::source::CargoSource;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// A Cargo config file that could not be used. Messages name the file and
/// never echo its content, which can hold registry credentials.
#[derive(Debug, Clone, PartialEq, Eq, Hash, thiserror::Error)]
pub enum ConfigError {
    #[error("{0} could not be read")]
    Unreadable(PathBuf),
    #[error("{0} could not be parsed")]
    Invalid(PathBuf),
    #[error("invalid Cargo config include in {0}")]
    Include(PathBuf),
}

/// The Cargo configuration visible from one workspace root.
pub struct CargoConfig {
    files: Result<Vec<(PathBuf, toml::Table)>, ConfigError>,
}

enum ConfiguredIndex<'a> {
    Missing,
    Index(&'a str),
    Invalid(RegistryUnavailable),
}

impl CargoConfig {
    pub fn load(context_dir: &Path) -> Self {
        Self {
            files: Self::load_files(context_dir),
        }
    }

    /// An unreadable or unsupported config may contain a patch.
    pub fn may_declare_patch(&self) -> bool {
        match &self.files {
            Ok(files) => files.iter().any(|(_, table)| table.contains_key("patch")),
            Err(_) => true,
        }
    }

    /// Resolve an alternative registry using this workspace's config and the environment.
    pub fn resolve_registry(&self, name: &str) -> Result<CargoSource, RegistryUnavailable> {
        if name == "crates-io" {
            return Ok(CargoSource::CratesIo);
        }
        // Validate the files even if the environment provides an index. A
        // malformed setting in a valid file matters only if it takes effect.
        let files = self
            .files
            .as_ref()
            .map_err(|error| RegistryUnavailable::Config(error.clone()))?;
        let env_key = format!(
            "CARGO_REGISTRIES_{}_INDEX",
            name.to_ascii_uppercase().replace('-', "_")
        );
        let environment = std::env::var(&env_key);
        let index = match &environment {
            Ok(value) => value.as_str(),
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err(RegistryUnavailable::InvalidSetting(format!(
                    "{env_key} is not valid UTF-8"
                )));
            }
            Err(std::env::VarError::NotPresent) => match Self::configured_index(files, name) {
                ConfiguredIndex::Missing => {
                    return Err(RegistryUnavailable::Unconfigured(name.to_string()));
                }
                ConfiguredIndex::Index(index) => index,
                ConfiguredIndex::Invalid(reason) => return Err(reason),
            },
        };

        match CargoSource::from_index(index) {
            CargoSource::GitIndex => Err(RegistryUnavailable::GitIndex(name.to_string())),
            CargoSource::InvalidRegistry => Err(RegistryUnavailable::InvalidUrl(name.to_string())),
            source => Ok(source),
        }
    }

    pub fn resolve_source(
        &self,
        source: &check_updates_core::types::Source,
    ) -> Result<CargoSource, RegistryUnavailable> {
        use check_updates_core::types::Source;
        match source {
            Source::CratesIo => Ok(CargoSource::CratesIo),
            Source::CargoRegistry(name) => self.resolve_registry(name),
            Source::CargoRegistryIndex => Err(RegistryUnavailable::UnstableIndex),
            Source::InvalidCargoRegistry => Err(RegistryUnavailable::InvalidRegistryKey),
            _ => Err(RegistryUnavailable::Direct),
        }
    }

    fn load_files(context_dir: &Path) -> Result<Vec<(PathBuf, toml::Table)>, ConfigError> {
        let mut tables = Vec::new();
        for file in Self::config_files(context_dir)? {
            tables.extend(load_config_tree(file)?);
        }

        Ok(tables)
    }

    /// Cargo config files in precedence order, nearest first: `.cargo/config`
    /// (which wins over `config.toml` in the same directory) for `context_dir`
    /// and each ancestor, then Cargo home.
    fn config_files(context_dir: &Path) -> Result<Vec<PathBuf>, ConfigError> {
        // "." has no parent components of its own. Begin the walk at
        // the actual directory, including when reached through a symlink.
        let context_dir = std::fs::canonicalize(context_dir)
            .map_err(|_| ConfigError::Unreadable(context_dir.to_path_buf()))?;
        let mut dirs: Vec<PathBuf> = context_dir.ancestors().map(|d| d.join(".cargo")).collect();
        let cargo_home = std::env::var_os("CARGO_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cargo")));
        if let Some(home) = cargo_home {
            dirs.push(home);
        }

        let mut seen = HashSet::new();
        let mut files = Vec::new();
        for dir in dirs {
            // `config` beats `config.toml`. A file that exists but whose metadata
            // cannot be read is an error, not a reason to fall to the next one.
            let mut chosen = None;
            for candidate in ["config", "config.toml"].map(|name| dir.join(name)) {
                match std::fs::metadata(&candidate) {
                    Ok(meta) if meta.is_file() => {
                        chosen = Some(candidate);
                        break;
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return Err(ConfigError::Unreadable(candidate)),
                }
            }
            if let Some(file) = chosen {
                let identity = std::fs::canonicalize(&file).unwrap_or_else(|_| file.clone());
                if seen.insert(identity) {
                    files.push(file);
                }
            }
        }
        Ok(files)
    }

    /// The first index setting in precedence order, including malformed settings.
    fn configured_index<'a>(
        files: &'a [(PathBuf, toml::Table)],
        name: &str,
    ) -> ConfiguredIndex<'a> {
        for (file, table) in files {
            let Some(registries) = table.get("registries") else {
                continue;
            };
            let Some(registries) = registries.as_table() else {
                return ConfiguredIndex::Invalid(RegistryUnavailable::InvalidSetting(format!(
                    "[registries] in {} is not a table",
                    file.display()
                )));
            };
            let Some(registry) = registries.get(name) else {
                continue;
            };
            let Some(registry) = registry.as_table() else {
                return ConfiguredIndex::Invalid(RegistryUnavailable::InvalidSetting(format!(
                    "registries.{name} in {} is not a table",
                    file.display()
                )));
            };
            match registry.get("index") {
                None => continue,
                Some(toml::Value::String(index)) => return ConfiguredIndex::Index(index),
                Some(_) => {
                    return ConfiguredIndex::Invalid(RegistryUnavailable::InvalidSetting(format!(
                        "registries.{name}.index in {} is not a string",
                        file.display()
                    )));
                }
            }
        }
        ConfiguredIndex::Missing
    }
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum ConfigInclude {
    Path(String),
    Table {
        path: String,
        #[serde(default)]
        optional: bool,
    },
}

/// Read one discovered config and its includes, highest precedence first.
/// Keep each setting's file so callers can resolve config-relative paths.
pub(crate) fn load_config_tree(file: PathBuf) -> Result<Vec<(PathBuf, toml::Table)>, ConfigError> {
    let mut tables = Vec::new();
    read_config(file, false, &mut HashSet::new(), &mut tables)?;
    tables.reverse();
    Ok(tables)
}

fn read_config(
    file: PathBuf,
    optional: bool,
    seen: &mut HashSet<PathBuf>,
    tables: &mut Vec<(PathBuf, toml::Table)>,
) -> Result<(), ConfigError> {
    let content = match std::fs::read_to_string(&file) {
        Ok(content) => content,
        Err(error) if optional && error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(ConfigError::Unreadable(file)),
    };
    let identity =
        std::fs::canonicalize(&file).map_err(|_| ConfigError::Unreadable(file.clone()))?;
    // Only the active include chain counts: a file included from two siblings is not a cycle.
    if !seen.insert(identity.clone()) {
        return Err(ConfigError::Include(file));
    }
    // TOML errors can echo registry credentials from the offending line.
    let mut table: toml::Table = content
        .parse()
        .map_err(|_| ConfigError::Invalid(file.clone()))?;
    if let Some(include) = table.remove("include") {
        let entries: Vec<ConfigInclude> = include
            .try_into()
            .map_err(|_| ConfigError::Include(file.clone()))?;
        let directory = file
            .parent()
            .ok_or_else(|| ConfigError::Include(file.clone()))?;
        for entry in entries {
            let (path, optional) = match entry {
                ConfigInclude::Path(path) => (path, false),
                ConfigInclude::Table { path, optional } => (path, optional),
            };
            if Path::new(&path).extension() != Some(OsStr::new("toml"))
                || path.contains(['*', '?', '[', ']', '{', '}'])
            {
                return Err(ConfigError::Include(file));
            }
            read_config(directory.join(path), optional, seen, tables)?;
        }
    }
    seen.remove(&identity);
    tables.push((file, table));
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn configured_crates_io_spelling_resolves_to_crates_io() {
        let root = TempDir::new().unwrap();
        std::fs::create_dir(root.path().join(".cargo")).unwrap();
        std::fs::write(
            root.path().join(".cargo/config.toml"),
            "[registries.public-spelling]\nindex = \"sparse+https://index.crates.io/\"\n",
        )
        .unwrap();
        let config = CargoConfig::load(root.path());
        assert_eq!(
            config.resolve_registry("crates-io"),
            Ok(CargoSource::CratesIo)
        );
        assert_eq!(
            config.resolve_registry("public-spelling"),
            Ok(CargoSource::CratesIo)
        );
    }

    #[test]
    fn wrongly_typed_registry_tables_do_not_fall_through() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("ws");
        std::fs::create_dir_all(root.join(".cargo")).unwrap();
        std::fs::create_dir_all(tmp.path().join(".cargo")).unwrap();
        std::fs::write(
            tmp.path().join(".cargo/config.toml"),
            "[registries.priv]\nindex = \"sparse+https://outer.test/\"\n",
        )
        .unwrap();
        for nearer in [
            "registries = \"invalid\"\n",
            "[registries]\npriv = \"invalid\"\n",
            "[registries.priv]\nindex = 123\n",
        ] {
            std::fs::write(root.join(".cargo/config.toml"), nearer).unwrap();
            assert!(
                matches!(
                    CargoConfig::configured_index(&CargoConfig::load(&root).files.unwrap(), "priv"),
                    ConfiguredIndex::Invalid(_)
                ),
                "{nearer}"
            );
        }
        // A broken file further out is caught even when a nearer one answers.
        std::fs::write(
            root.join(".cargo/config.toml"),
            "[registries.priv]\nindex = \"sparse+https://inner.test/\"\n",
        )
        .unwrap();
        std::fs::write(
            tmp.path().join(".cargo/config.toml"),
            "include = \"x.toml\"\n",
        )
        .unwrap();
        assert!(CargoConfig::load(&root).resolve_registry("priv").is_err());
    }

    #[test]
    fn nearest_config_wins_and_config_beats_config_toml() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("ws");
        std::fs::create_dir_all(root.join(".cargo")).unwrap();
        std::fs::create_dir_all(tmp.path().join(".cargo")).unwrap();
        std::fs::write(
            tmp.path().join(".cargo/config.toml"),
            "[registries.priv]\nindex = \"sparse+https://outer.test/\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join(".cargo/config.toml"),
            "[registries.priv]\nindex = \"sparse+https://ignored.test/\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join(".cargo/config"),
            "[registries.priv]\nindex = \"sparse+https://inner.test/\"\n",
        )
        .unwrap();
        let snapshot = CargoConfig::load(&root);
        let files = snapshot.files.as_ref().unwrap();
        assert!(matches!(
            CargoConfig::configured_index(files, "priv"),
            ConfiguredIndex::Index("sparse+https://inner.test/")
        ));

        // A nearer table without `index` does not hide the outer one.
        std::fs::write(
            root.join(".cargo/config"),
            "[registries.priv]\ntoken = \"x\"\n",
        )
        .unwrap();
        assert!(matches!(
            CargoConfig::configured_index(files, "priv"),
            ConfiguredIndex::Index("sparse+https://inner.test/")
        ));
        assert!(matches!(
            CargoConfig::configured_index(&CargoConfig::load(&root).files.unwrap(), "priv"),
            ConfiguredIndex::Index("sparse+https://outer.test/")
        ));
    }

    #[test]
    fn included_registry_and_patch_use_cargo_precedence() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join(".cargo");
        std::fs::create_dir_all(dir.join("shared")).unwrap();
        let config = dir.join("config.toml");
        let includes = "include = ['early.toml', { path = 'shared/later.toml' }, { path = 'missing.toml', optional = true }]\n";
        std::fs::write(&config, includes).unwrap();
        std::fs::write(
            dir.join("early.toml"),
            "[registries.fixture]\nindex = 'sparse+https://early.test/'\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("shared/later.toml"),
            "include = ['nested.toml']\n[registries.fixture]\ntoken = 'unused'\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("shared/nested.toml"),
            "[registries.fixture]\nindex = 'sparse+https://nested.test/'\n[patch.crates-io]\nfoo = { path = '../foo' }\n",
        )
        .unwrap();

        let loaded = CargoConfig::load(tmp.path());
        assert!(loaded.may_declare_patch());
        assert!(matches!(
            CargoConfig::configured_index(&loaded.files.unwrap(), "fixture"),
            ConfiguredIndex::Index("sparse+https://nested.test/")
        ));

        std::fs::write(
            config,
            format!("{includes}[registries.fixture]\nindex = 'sparse+https://local.test/'\n"),
        )
        .unwrap();
        assert!(matches!(
            CargoConfig::configured_index(&CargoConfig::load(tmp.path()).files.unwrap(), "fixture"),
            ConfiguredIndex::Index("sparse+https://local.test/")
        ));
    }

    #[test]
    fn invalid_include_tree_cannot_supply_a_registry() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join(".cargo");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("cycle.toml"), "include = ['config.toml']\n").unwrap();
        std::fs::write(dir.join("broken.toml"), "[registries\n").unwrap();
        for include in [
            "'scalar.toml'",
            "['missing.toml']",
            "['cycle.toml']",
            "[{ path = 'broken.toml', optional = true }]",
            "[{ path = 'bad-extension', optional = true }]",
        ] {
            std::fs::write(
                dir.join("config.toml"),
                format!("include = {include}\n[registries.fixture]\nindex = 'sparse+https://local.test/'\n"),
            )
            .unwrap();
            let config = CargoConfig::load(tmp.path());
            assert!(config.resolve_registry("fixture").is_err(), "{include}");
            assert!(config.may_declare_patch(), "{include}");
        }
    }
}
