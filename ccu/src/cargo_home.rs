use anyhow::{Context, Result};
use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

/// Resolve the root used by a global Cargo install listing.
pub(crate) fn install_root() -> Result<PathBuf> {
    let cwd = env::current_dir().context("could not determine current directory")?;
    let cargo_home = env::var_os("CARGO_HOME")
        .filter(|value| !value.is_empty())
        .map(|path| cwd.join(path))
        .or_else(|| env::home_dir().map(|home| home.join(".cargo")));
    resolve_install_root(
        &cwd,
        env::var_os("CARGO_INSTALL_ROOT").map(PathBuf::from),
        cargo_home,
    )
}

fn resolve_install_root(
    cwd: &Path,
    explicit_root: Option<PathBuf>,
    cargo_home: Option<PathBuf>,
) -> Result<PathBuf> {
    if let Some(root) = explicit_root {
        return Ok(cwd.join(root));
    }

    let home = cargo_home.context("could not determine Cargo home")?;
    Ok(configured_install_root(&home)?.unwrap_or(home))
}

fn configured_install_root(home: &Path) -> Result<Option<PathBuf>> {
    // Cargo starts global configuration discovery at Cargo home, walks the
    // ancestor .cargo directories, then reads Cargo home's config as a fallback.
    let directories = home
        .ancestors()
        .map(|directory| directory.join(".cargo"))
        .chain(std::iter::once(home.to_path_buf()));
    let mut visited = HashSet::new();
    for directory in directories {
        let identity = directory
            .canonicalize()
            .unwrap_or_else(|_| directory.clone());
        if !visited.insert(identity) {
            continue;
        }
        for name in ["config", "config.toml"] {
            let path = directory.join(name);
            match fs::read_to_string(&path) {
                Ok(contents) => {
                    let mut includes = HashSet::from([path.canonicalize()?]);
                    if let Some(root) = root_from_config(&path, &contents, &mut includes)? {
                        return Ok(Some(root));
                    }
                    // An existing legacy config takes precedence over config.toml.
                    break;
                }
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(config_read_error(&path, error)),
            }
        }
    }

    Ok(None)
}

fn root_from_config(
    path: &Path,
    contents: &str,
    includes: &mut HashSet<PathBuf>,
) -> Result<Option<PathBuf>> {
    let config: CargoConfig =
        toml::from_str(contents).with_context(|| format!("could not parse {}", path.display()))?;
    let directory = path
        .parent()
        .context("Cargo config has no parent directory")?;
    let mut included_root = None;
    for entry in config.include {
        let (file, optional) = match entry {
            ConfigInclude::Path(file) => (file, false),
            ConfigInclude::Table { path, optional } => (path, optional),
        };
        let file = directory.join(file);
        let contents = match fs::read_to_string(&file) {
            Ok(contents) => contents,
            Err(error) if optional && error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(config_read_error(&file, error)),
        };
        let identity = file.canonicalize()?;
        anyhow::ensure!(
            includes.insert(identity.clone()),
            "Cargo config include cycle at {}",
            file.display()
        );
        if let Some(root) = root_from_config(&file, &contents, includes)? {
            included_root = Some(root);
        }
        includes.remove(&identity);
    }

    let base = directory.parent().unwrap_or(directory);
    Ok(config
        .install
        .and_then(|install| install.root)
        .map(|root| base.join(root))
        .or(included_root))
}

fn config_read_error(path: &Path, error: io::Error) -> anyhow::Error {
    anyhow::Error::new(error).context(format!("could not read {}", path.display()))
}

#[derive(serde::Deserialize)]
struct CargoConfig {
    #[serde(default)]
    include: Vec<ConfigInclude>,
    install: Option<InstallConfig>,
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum ConfigInclude {
    Path(PathBuf),
    Table {
        path: PathBuf,
        #[serde(default)]
        optional: bool,
    },
}

#[derive(serde::Deserialize)]
struct InstallConfig {
    root: Option<PathBuf>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_root_precedence_and_config_relative_paths() -> Result<()> {
        let temp = tempfile::TempDir::new_in(env!("CARGO_MANIFEST_DIR"))?;
        let cwd = temp.path();
        let home = cwd.join("custom-cargo-home");
        std::fs::create_dir(&home)?;

        let resolve = |explicit_root| resolve_install_root(cwd, explicit_root, Some(home.clone()));
        assert_eq!(resolve(None)?, home);

        std::fs::write(home.join("config.toml"), "[install]\nroot = 'from-toml'\n")?;
        assert_eq!(resolve(None)?, cwd.join("from-toml"));

        std::fs::create_dir(home.join("shared"))?;
        std::fs::write(
            home.join("shared/install.toml"),
            "[install]\nroot = 'included'\n",
        )?;
        std::fs::write(
            home.join("config.toml"),
            "include = ['shared/install.toml']\n",
        )?;
        assert_eq!(resolve(None)?, home.join("included"));

        std::fs::write(home.join("config"), "[install]\nroot = 'from-legacy'\n")?;
        assert_eq!(resolve(None)?, cwd.join("from-legacy"));
        assert_eq!(resolve(Some("from-env".into()))?, cwd.join("from-env"));
        Ok(())
    }
}
