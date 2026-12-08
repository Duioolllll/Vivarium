use std::fs::{self, DirBuilder, File};
use std::io::{self, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use tempfile::NamedTempFile;

#[derive(Debug)]
pub(crate) enum Saved {
    Unchanged,
    Written { backup: Option<PathBuf> },
}

pub(crate) fn read_optional(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("could not read {}", path.display())),
    }
}

pub(crate) fn config_dir() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("XDG_CONFIG_HOME") {
        return Ok(path.into());
    }
    Ok(PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(".config"))
}

pub(crate) fn config_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("vivarium/vivarium.toml"))
}

pub(crate) fn config(path: &Path, original: Option<&str>, contents: &str) -> Result<Saved> {
    write(path, original, contents, true, |_| Ok(()))
        .map_err(|error| anyhow::anyhow!("could not save {}. {error:#}", path.display()))
}

pub(super) fn unit(path: &Path, original: Option<&str>, contents: &str) -> Result<()> {
    write(path, original, contents, false, |_| Ok(()))?;
    Ok(())
}

pub(super) fn lock(dir: &File) -> Result<()> {
    rustix::fs::flock(dir, rustix::fs::FlockOperation::NonBlockingLockExclusive)
        .context("another process is updating this directory")
}

pub(super) fn sync_remove(path: &Path) -> Result<()> {
    fs::remove_file(path)?;
    File::open(path.parent().context("file has no parent directory")?)?.sync_all()?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
enum Stage {
    FileSync,
    Rename,
    DirectorySync,
}

fn write(
    path: &Path,
    original: Option<&str>,
    contents: &str,
    backup: bool,
    check: impl Fn(Stage) -> io::Result<()>,
) -> Result<Saved> {
    let parent = path.parent().context("file has no parent directory")?;
    if original != Some(contents) {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    let dir = File::open(parent)?;
    lock(&dir)?;
    if read_optional(path)?.as_deref() != original {
        bail!("the file changed while it was open. Review the latest version and try again");
    }
    if original == Some(contents) {
        return Ok(Saved::Unchanged);
    }

    let permissions = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Some(metadata.permissions()),
        Ok(_) => bail!("the destination is not a regular file"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let stage = |text: &str| -> Result<NamedTempFile> {
        let mut file = NamedTempFile::new_in(parent)?;
        if let Some(permissions) = &permissions {
            file.as_file().set_permissions(permissions.clone())?;
        }
        file.write_all(text.as_bytes())?;
        check(Stage::FileSync)?;
        file.as_file().sync_all()?;
        Ok(file)
    };
    let next = stage(contents)?;
    let restore = original
        .map(|_| -> Result<_> {
            let dir = tempfile::tempdir_in(parent)?;
            fs::hard_link(path, dir.path().join("original"))?;
            Ok(dir)
        })
        .transpose()?;
    let backup_path = match original {
        Some(original) if backup => {
            let copy = stage(original)?;
            let stamp: chrono::DateTime<chrono::Utc> = std::time::SystemTime::now().into();
            let filename = path
                .file_name()
                .context("file has no name")?
                .to_string_lossy();
            let target = parent.join(format!(
                "{filename}.bak-{}",
                stamp.format("%Y%m%dT%H%M%S%.9fZ")
            ));
            copy.persist_noclobber(&target)?;
            Some(target)
        }
        _ => None,
    };
    let replace = (|| -> Result<()> {
        if backup_path.is_some() {
            dir.sync_all()?;
        }
        check(Stage::Rename)?;
        next.persist(path)?;
        if let Err(error) = check(Stage::DirectorySync).and_then(|()| dir.sync_all()) {
            let rollback = match &restore {
                Some(restore) => fs::rename(restore.path().join("original"), path),
                None => fs::remove_file(path),
            };
            if let Err(rollback_error) = rollback {
                // Retain the original inode when the filesystem also rejects rollback.
                if let Some(restore) = restore {
                    let recovery = restore.keep().join("original");
                    bail!("directory sync failed ({error}) and rollback failed ({rollback_error}). Recovery copy: {}", recovery.display());
                }
                bail!("directory sync failed ({error}) and rollback failed ({rollback_error})");
            }
            dir.sync_all()
                .context("the original was restored but the directory could not be synced")?;
            return Err(error.into());
        }
        Ok(())
    })();
    if let Err(error) = replace {
        if let Some(path) = backup_path {
            let _ = fs::remove_file(path);
        }
        let _ = dir.sync_all();
        return Err(error);
    }
    Ok(Saved::Written {
        backup: backup_path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const ORIGINAL: &str = "[admission]\nmax_agents = 1\n";
    const NEW: &str = "[admission]\nmax_agents = 2\n";

    #[test]
    fn failures_restore_original_and_remove_temporary_files() {
        use std::os::unix::fs::MetadataExt;
        for failing_stage in [Stage::FileSync, Stage::Rename, Stage::DirectorySync] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("vivarium.toml");
            fs::write(&path, ORIGINAL).unwrap();
            let inode = fs::metadata(&path).unwrap().ino();
            let result = write(&path, Some(ORIGINAL), NEW, true, |stage| {
                if stage == failing_stage {
                    return Err(io::Error::other("injected failure"));
                }
                Ok(())
            });
            assert!(result.is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), ORIGINAL);
            assert_eq!(fs::metadata(path).unwrap().ino(), inode);
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn read_only_directory_leaves_the_config_alone() {
        // Root can write through directory mode bits.
        if rustix::process::geteuid().is_root() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vivarium.toml");
        fs::write(&path, ORIGINAL).unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o500)).unwrap();
        let result = config(&path, Some(ORIGINAL), NEW);
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), ORIGINAL);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn unchanged_leaves_inode_and_backups_alone() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vivarium.toml");
        fs::write(&path, ORIGINAL).unwrap();
        let saved = config(&path, Some(ORIGINAL), NEW).unwrap();
        let Saved::Written {
            backup: Some(backup),
        } = saved
        else {
            panic!("expected backup")
        };
        assert_eq!(fs::read_to_string(backup).unwrap(), ORIGINAL);
        let metadata = fs::metadata(&path).unwrap();
        assert!(matches!(
            config(&path, Some(NEW), NEW).unwrap(),
            Saved::Unchanged
        ));
        assert_eq!(fs::metadata(&path).unwrap().ino(), metadata.ino());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
        assert!(config(&path, Some(ORIGINAL), ORIGINAL).is_err());
    }
}
