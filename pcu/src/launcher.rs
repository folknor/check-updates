//! Telling "this tool is not installed" from "this tool is installed but
//! could not be started".

use std::fs;
use std::path::Path;

/// Did a spawn fail because the program itself is absent?
///
/// A missing script interpreter (or symlink target) also yields `NotFound`, so
/// the program's own presence is checked rather than trusting the error kind:
/// a uv or pipx launcher whose interpreter vanished is broken, not absent.
pub(crate) fn missing_launcher(program: &str, err: &std::io::Error) -> bool {
    if err.kind() != std::io::ErrorKind::NotFound {
        return false;
    }
    let program = Path::new(program);
    if program.components().count() > 1 {
        return !launcher_exists(program);
    }
    !std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| launcher_exists(&dir.join(program)))
    })
}

fn launcher_exists(path: &Path) -> bool {
    let is_launcher = |path: &Path| {
        fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file() || metadata.is_symlink())
    };
    is_launcher(path) || (cfg!(windows) && is_launcher(&path.with_extension("exe")))
}
