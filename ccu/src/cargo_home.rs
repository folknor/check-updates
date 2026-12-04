use crate::cargo_config::load_config_tree;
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
            match fs::metadata(&path) {
                Ok(_) => {
                    if let Some(root) = root_from_config(path)? {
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

fn root_from_config(path: PathBuf) -> Result<Option<PathBuf>> {
    let mut root = None;
    for (file, mut table) in load_config_tree(path)? {
        let Some(install) = table.remove("install") else {
            continue;
        };
        let install: InstallConfig = install
            .try_into()
            .map_err(|_| anyhow::anyhow!("invalid [install] in {}", file.display()))?;
        if root.is_none()
            && let Some(path) = install.root
        {
            let directory = file
                .parent()
                .context("Cargo config has no parent directory")?;
            let base = directory.parent().unwrap_or(directory);
            root = Some(base.join(path));
        }
    }
    Ok(root)
}

fn config_read_error(path: &Path, error: io::Error) -> anyhow::Error {
    anyhow::Error::new(error).context(format!("could not read {}", path.display()))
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
            "include = [{ path = 'missing.toml', optional = true }, 'shared/install.toml']\n",
        )?;
        assert_eq!(resolve(None)?, home.join("included"));

        std::fs::write(
            home.join("config.toml"),
            "include = ['shared/install.toml']\n[install]\nroot = 'from-parent'\n",
        )?;
        assert_eq!(resolve(None)?, cwd.join("from-parent"));

        std::fs::write(home.join("config"), "[install]\nroot = 'from-legacy'\n")?;
        assert_eq!(resolve(None)?, cwd.join("from-legacy"));
        assert_eq!(resolve(Some("from-env".into()))?, cwd.join("from-env"));
        Ok(())
    }
}
