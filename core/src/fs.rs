//! Atomic manifest replacement, shared by every updater.
//!
//! ccu, pcu and ncu each rewrite a user's manifest in place. A plain
//! `fs::write` truncates the file first and fills it afterwards, so a crash,
//! a signal or a full disk between those two steps leaves an empty or partial
//! `Cargo.toml`/`pyproject.toml`/`package.json` behind. Writing to a sibling
//! temporary file and renaming it over the original makes the swap atomic on
//! every supported platform, because the rename is same-directory. The
//! replacement file is synced first. On Unix, the containing directory is
//! synced after the rename on a best-effort basis for power-loss durability.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use thiserror::Error;

/// Why [`write_atomically`] could not replace the file.
#[derive(Debug, Error)]
pub enum AtomicWriteError {
    #[error("failed to write temporary file {path}")]
    Temp {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("failed to replace {path}")]
    Rename {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Replace the contents of `path` through a sibling temporary file and a rename.
/// A symlink to an existing file is preserved and its target is replaced.
/// Existing permissions are copied before the file is synced and renamed.
/// On Unix, temporary files are created with mode at most `0o600`.
pub fn write_atomically(path: &Path, bytes: &[u8]) -> Result<(), AtomicWriteError> {
    replace_file(path, bytes, None)
}

pub(crate) fn write_if_unchanged(
    path: &Path,
    bytes: &[u8],
    expected: &[u8],
) -> Result<(), AtomicWriteError> {
    replace_file(path, bytes, Some(expected))
}

fn replace_file(
    path: &Path,
    bytes: &[u8],
    expected: Option<&[u8]>,
) -> Result<(), AtomicWriteError> {
    let resolve_error = |source| AtomicWriteError::Rename {
        path: path.to_path_buf(),
        source,
    };
    // Manifest snapshots already name the canonical file. Following a new
    // symlink here could redirect the edit even if the bytes still match.
    let check_destination = || {
        if fs::canonicalize(path).map_err(resolve_error)? != path {
            return Err(resolve_error(io::Error::other(
                "manifest destination changed",
            )));
        }
        Ok(())
    };
    let (target, permissions) = if expected.is_some() {
        check_destination()?;
        (
            path.to_path_buf(),
            Some(fs::metadata(path).map_err(resolve_error)?.permissions()),
        )
    } else {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_symlink() => {
                let target = fs::canonicalize(path).map_err(resolve_error)?;
                let permissions = fs::metadata(&target).map_err(resolve_error)?.permissions();
                (target, Some(permissions))
            }
            Ok(meta) => (path.to_path_buf(), Some(meta.permissions())),
            Err(err) if err.kind() == io::ErrorKind::NotFound => (path.to_path_buf(), None),
            Err(err) => return Err(resolve_error(err)),
        }
    };
    let (tmp_path, mut file) = create_temp_file(&target)?;

    let prepared = (|| {
        file.write_all(bytes)?;
        if let Some(permissions) = permissions {
            file.set_permissions(permissions)?;
        }
        file.sync_all()
    })();
    drop(file);

    let result = prepared
        .map_err(|source| AtomicWriteError::Temp {
            path: tmp_path.clone(),
            source,
        })
        .and_then(|()| {
            if let Some(expected) = expected {
                check_destination()?;
                let current = fs::read(&target).map_err(resolve_error)?;
                if current != expected {
                    return Err(resolve_error(io::Error::other(
                        "contents changed before writing",
                    )));
                }
            }
            // Rename is atomic, but the portable filesystem API has no
            // compare-and-replace operation. An editor can still change the
            // destination after this check and before the rename.
            fs::rename(&tmp_path, &target).map_err(|source| AtomicWriteError::Rename {
                path: target,
                source,
            })
        });

    if result.is_err() {
        let _ = fs::remove_file(&tmp_path);
        return result;
    }

    #[cfg(unix)]
    {
        // The temporary file and resolved target share a directory. A bare
        // filename has an empty parent path, which must be opened as `.`.
        let dir = tmp_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        // The rename has already replaced the file. Opening or syncing the
        // directory can fail due to permissions or filesystem limitations.
        let _ = fs::File::open(dir).and_then(|dir| dir.sync_all());
    }

    Ok(())
}

fn create_temp_file(target: &Path) -> Result<(PathBuf, fs::File), AtomicWriteError> {
    static NEXT_TEMP_ID: AtomicUsize = AtomicUsize::new(0);

    let dir = target.parent().unwrap_or_else(|| Path::new("."));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        options.mode(0o600);
    }

    loop {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!(".check-updates-{}-{id}.tmp", std::process::id()));
        match options.open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(source) => return Err(AtomicWriteError::Temp { path, source }),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn replaces_contents_and_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manifest.toml");
        fs::write(&path, "old").unwrap();

        write_atomically(&path, b"new").unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name())
            .filter(|n| n != "manifest.toml")
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn a_snapshot_mismatch_cleans_up_and_keeps_the_current_contents() {
        let dir = tempfile::tempdir_in(".").unwrap();
        let path = dir.path().join("manifest.toml");
        fs::write(&path, "edited").unwrap();

        let err = write_if_unchanged(&path.canonicalize().unwrap(), b"new", b"old").unwrap_err();

        let AtomicWriteError::Rename { source, .. } = err else {
            panic!("expected replacement to be refused: {err}");
        };
        assert_eq!(source.to_string(), "contents changed before writing");
        assert_eq!(fs::read(&path).unwrap(), b"edited");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_failed_rename_cleans_up_and_keeps_the_original() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manifest.toml");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("original"), "old").unwrap();

        let err = write_atomically(&path, b"new").unwrap_err();
        assert!(matches!(err, AtomicWriteError::Rename { .. }), "{err}");
        assert_eq!(fs::read_to_string(path.join("original")).unwrap(), "old");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    #[cfg(unix)]
    fn replaces_the_target_of_relative_symlink_chains() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("manifest.toml"), "old").unwrap();
        symlink("manifest.toml", target.join("alias")).unwrap();
        let path = dir.path().join("manifest.toml");
        symlink("real/alias", &path).unwrap();

        write_atomically(&path, b"new").unwrap();

        assert_eq!(fs::read_link(&path).unwrap(), Path::new("real/alias"));
        assert_eq!(
            fs::read_link(target.join("alias")).unwrap(),
            Path::new("manifest.toml")
        );
        assert_eq!(fs::read(target.join("manifest.toml")).unwrap(), b"new");
    }

    #[test]
    #[cfg(unix)]
    fn keeps_dangling_symlinks_on_error() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manifest.toml");
        symlink("missing.toml", &path).unwrap();

        assert!(write_atomically(&path, b"new").is_err());

        assert_eq!(fs::read_link(&path).unwrap(), Path::new("missing.toml"));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    #[cfg(unix)]
    fn creates_a_private_temporary_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let (path, file) = create_temp_file(&dir.path().join("manifest.toml")).unwrap();

        let mode = file.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o177, 0);
        drop(file);
        assert!(path.is_file());
    }

    #[test]
    #[cfg(unix)]
    fn preserves_permission_bits() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("manifest.toml");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();

        write_atomically(&path, b"new").unwrap();

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640, "mode was {mode:o}");
    }
}
