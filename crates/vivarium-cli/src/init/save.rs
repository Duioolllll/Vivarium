use std::collections::hash_map::DefaultHasher;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::hash::{BuildHasher, Hash, Hasher, RandomState};
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use rustix::fs::{self as at, AtFlags, FlockOperation, Mode, OFlags, RenameFlags};
use rustix::io::Errno;

const MAX_FILE_SIZE: u64 = 1024 * 1024;
const PRIVATE: Mode = Mode::RUSR.union(Mode::WUSR);
const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

#[derive(Debug)]
pub(crate) enum Saved {
    Unchanged,
    Written { backup: Option<PathBuf> },
}

pub(crate) fn read_optional(path: &Path) -> Result<Option<String>> {
    let read = || -> Result<_> {
        let Some(target) = Target::open(path, false)? else {
            return Ok(None);
        };
        Ok(target.read()?.map(|snapshot| snapshot.contents))
    };
    read().map_err(|error| anyhow!("could not read {}. {error:#}", path.display()))
}

pub(crate) fn config_dir() -> Result<PathBuf> {
    let path = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(".config"),
    };
    match fs::symlink_metadata(&path) {
        Ok(info) if info.is_symlink() => {
            let owner = rustix::process::geteuid().as_raw();
            let resolved = fs::canonicalize(&path)?;
            if info.uid() != owner || fs::metadata(&resolved)?.uid() != owner {
                bail!(
                    "the config home symlink must point to a directory owned by the current user"
                );
            }
            Ok(resolved)
        }
        Ok(_) => Ok(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(path),
        Err(error) => Err(error).with_context(|| format!("cannot access {}", path.display())),
    }
}

pub(crate) fn config_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("vivarium/vivarium.toml"))
}

pub(crate) fn config(path: &Path, original: Option<&str>, contents: &str) -> Result<Saved> {
    write_config(path, original, contents, |_| Ok(()))
        .map_err(|error| anyhow!("could not save {}. {error:#}", path.display()))
}

pub(super) fn open_directory(path: &Path, create: bool) -> io::Result<File> {
    let mut dir = File::from(at::open(
        if path.is_absolute() { "/" } else { "." },
        DIRECTORY,
        Mode::empty(),
    )?);
    for component in path.components() {
        let name = match component {
            std::path::Component::RootDir | std::path::Component::CurDir => continue,
            component => component.as_os_str(),
        };
        let next = match at::openat(&dir, name, DIRECTORY, Mode::empty()) {
            Err(Errno::NOENT) if create => {
                match at::mkdirat(&dir, name, Mode::RWXU) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(error) => return Err(error.into()),
                }
                at::openat(&dir, name, DIRECTORY, Mode::empty())
            }
            result => result,
        }?;
        dir = File::from(next);
    }
    Ok(dir)
}

/// How long to wait for a directory lock before reporting a concurrent update.
///
/// A short wait matters even without a real competitor: a child forked by another
/// thread briefly shares this descriptor (and its flock) until it execs, because
/// close-on-exec only applies at exec time.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

pub(super) fn lock(dir: &File) -> Result<()> {
    let deadline = std::time::Instant::now() + LOCK_WAIT;
    loop {
        match at::flock(dir, FlockOperation::NonBlockingLockExclusive) {
            Err(Errno::WOULDBLOCK) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            result => return result.context("another process is updating this directory"),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Stage {
    FileSync,
    Rename,
    Verify,
    DirectorySync,
}

fn write_config(
    path: &Path,
    original: Option<&str>,
    contents: &str,
    check: impl Fn(Stage) -> io::Result<()>,
) -> Result<Saved> {
    let target =
        Target::open(path, original != Some(contents))?.context("config directory disappeared")?;
    lock(&target.dir)?;
    let installation = target.write(original, contents, check)?;
    Ok(match installation {
        Some(installed) => Saved::Written {
            backup: installed.backup_path(),
        },
        None => Saved::Unchanged,
    })
}

#[derive(PartialEq, Eq)]
struct Identity {
    dev: u64,
    ino: u64,
    hash: u64,
}

impl Identity {
    fn of(file: &File, contents: &str) -> io::Result<Self> {
        let info = file.metadata()?;
        let mut hash = DefaultHasher::new();
        contents.hash(&mut hash);
        Ok(Self {
            dev: info.dev(),
            ino: info.ino(),
            hash: hash.finish(),
        })
    }
}

pub(super) struct Snapshot {
    pub(super) contents: String,
    identity: Identity,
    stat: at::Stat,
}

pub(super) struct Target<'a> {
    dir: File,
    path: &'a Path,
    name: &'a OsStr,
}

impl<'a> Target<'a> {
    pub(super) fn open(path: &'a Path, create: bool) -> Result<Option<Self>> {
        let parent = path.parent().context("file has no parent directory")?;
        let name = path.file_name().context("file has no name")?;
        match open_directory(parent, create) {
            Ok(dir) => Ok(Some(Self { dir, path, name })),
            Err(error) if error.kind() == io::ErrorKind::NotFound && !create => Ok(None),
            Err(error) => Err(error).with_context(|| format!("cannot open {}", parent.display())),
        }
    }

    pub(super) fn is_visible(&self) -> bool {
        let Some(parent) = self.path.parent() else {
            return false;
        };
        let Ok(original) = self.dir.metadata() else {
            return false;
        };
        open_directory(parent, false)
            .and_then(|dir| dir.metadata())
            .is_ok_and(|dir| (dir.dev(), dir.ino()) == (original.dev(), original.ino()))
    }

    pub(super) fn matches(&self, original: Option<&Snapshot>) -> bool {
        self.read().is_ok_and(|current| {
            current.as_ref().map(|entry| &entry.identity) == original.map(|entry| &entry.identity)
                && self.name_matches(current.as_ref())
        })
    }

    fn name_matches(&self, snapshot: Option<&Snapshot>) -> bool {
        match (
            at::statat(&self.dir, self.name, AtFlags::SYMLINK_NOFOLLOW),
            snapshot,
        ) {
            (Ok(current), Some(snapshot)) => {
                let before = &snapshot.stat;
                current.st_dev == before.st_dev
                    && current.st_ino == before.st_ino
                    && current.st_size == before.st_size
                    && (current.st_ctime, current.st_ctime_nsec)
                        == (before.st_ctime, before.st_ctime_nsec)
                    && (current.st_mtime, current.st_mtime_nsec)
                        == (before.st_mtime, before.st_mtime_nsec)
            }
            (Err(Errno::NOENT), None) => true,
            _ => false,
        }
    }

    pub(super) fn read(&self) -> Result<Option<Snapshot>> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let file = match at::openat(&self.dir, self.name, flags, Mode::empty()) {
            Ok(fd) => File::from(fd),
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let info = file.metadata()?;
        if !info.is_file() {
            bail!("{} is not a regular file", self.path.display());
        }
        if info.len() > MAX_FILE_SIZE {
            bail!("{} exceeds the 1 MiB size limit", self.path.display());
        }
        let stat = at::fstat(&file)?;
        let mut contents = String::new();
        (&file)
            .take(MAX_FILE_SIZE + 1)
            .read_to_string(&mut contents)?;
        if contents.len() as u64 > MAX_FILE_SIZE {
            bail!("{} exceeds the 1 MiB size limit", self.path.display());
        }
        let identity = Identity::of(&file, &contents)?;
        Ok(Some(Snapshot {
            contents,
            identity,
            stat,
        }))
    }

    pub(super) fn install(
        &self,
        original: Option<&str>,
        contents: &str,
    ) -> Result<Option<Installed<'_>>> {
        lock(&self.dir)?;
        self.write(original, contents, |_| Ok(()))
            .with_context(|| format!("cannot install {}", self.path.display()))
    }

    // Both callers hold the directory flock through installation and rollback.
    fn write(
        &self,
        original: Option<&str>,
        contents: &str,
        check: impl Fn(Stage) -> io::Result<()>,
    ) -> Result<Option<Installed<'_>>> {
        let current = self.read()?;
        if current.as_ref().map(|snapshot| snapshot.contents.as_str()) != original {
            bail!("the file changed while it was open. Review the latest version and try again");
        }
        if original == Some(contents) {
            return Ok(None);
        }
        if contents.len() as u64 > MAX_FILE_SIZE {
            bail!("the new file exceeds the 1 MiB size limit");
        }
        let stage = |text: &str| -> Result<_> {
            let (entry, mut file) = Temporary::create(&self.dir, |name| {
                let flags = OFlags::WRONLY
                    | OFlags::CREATE
                    | OFlags::EXCL
                    | OFlags::NOFOLLOW
                    | OFlags::CLOEXEC;
                at::openat(&self.dir, name, flags, PRIVATE).map(File::from)
            })?;
            // Ensure 0600 even when the caller's umask removes owner permissions.
            at::fchmod(&file, PRIVATE)?;
            file.write_all(text.as_bytes())?;
            check(Stage::FileSync)?;
            file.sync_all()?;
            Ok((entry, file))
        };
        let (next, file) = stage(contents)?;
        let identity = Identity::of(&file, contents)?;
        let restore = original
            .map(|_| {
                Temporary::create(&self.dir, |name| {
                    at::linkat(&self.dir, self.name, &self.dir, name, AtFlags::empty())
                })
                .map(|(entry, ())| entry)
            })
            .transpose()?;
        let backup = original
            .map(|original| -> Result<_> {
                let (copy, _) = stage(original)?;
                let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S%.9fZ").to_string();
                let name = format!("{}.bak-{stamp}", self.name.to_string_lossy());
                at::linkat(&self.dir, &copy.name, &self.dir, &name, AtFlags::empty())?;
                Ok(Temporary {
                    dir: &self.dir,
                    name,
                    cleanup: true,
                })
            })
            .transpose()?;

        if backup.is_some() {
            self.dir.sync_all()?;
        }
        check(Stage::Rename)?;
        let verified = self
            .read()
            .context("cannot recheck the file before replacing it")?;
        check(Stage::Verify)?;
        if verified.as_ref().map(|snapshot| &snapshot.identity)
            != current.as_ref().map(|snapshot| &snapshot.identity)
            || !self.name_matches(verified.as_ref())
        {
            bail!("the file changed while it was open. Review the latest version and try again");
        }
        if restore.is_some() {
            at::renameat(&self.dir, &next.name, &self.dir, self.name)?;
        } else {
            match at::renameat_with(
                &self.dir,
                &next.name,
                &self.dir,
                self.name,
                RenameFlags::NOREPLACE,
            ) {
                Err(Errno::EXIST) => {
                    bail!("the file changed while it was open. Review the latest version and try again");
                }
                result => result?,
            }
        }

        let mut installed = Installed {
            target: self,
            identity,
            _file: file,
            restore,
            backup,
        };
        if let Err(error) = check(Stage::DirectorySync).and_then(|()| self.dir.sync_all()) {
            match installed.rollback() {
                Ok(true) => return Err(error.into()),
                Ok(false) => bail!(
                    "directory sync failed ({error}). The installed file changed before rollback"
                ),
                Err(rollback) => {
                    bail!("directory sync failed ({error}) and rollback failed ({rollback:#})")
                }
            }
        }
        Ok(Some(installed))
    }
}

struct Temporary<'a> {
    dir: &'a File,
    name: String,
    cleanup: bool,
}

impl<'a> Temporary<'a> {
    fn create<T>(
        dir: &'a File,
        mut create: impl FnMut(&str) -> rustix::io::Result<T>,
    ) -> io::Result<(Self, T)> {
        let rng = RandomState::new();
        for attempt in 0..32 {
            let name = format!(".vivarium-{:016x}", rng.hash_one(attempt));
            match create(&name) {
                Ok(result) => {
                    return Ok((
                        Self {
                            dir,
                            name,
                            cleanup: true,
                        },
                        result,
                    ))
                }
                Err(Errno::EXIST) => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a temporary file",
        ))
    }
}

impl Drop for Temporary<'_> {
    fn drop(&mut self) {
        if self.cleanup {
            let _ = at::unlinkat(self.dir, &self.name, AtFlags::empty());
        }
    }
}

pub(super) struct Installed<'a> {
    target: &'a Target<'a>,
    identity: Identity,
    // Keep the inode alive throughout the transaction so it cannot be reused.
    _file: File,
    restore: Option<Temporary<'a>>,
    backup: Option<Temporary<'a>>,
}

impl Installed<'_> {
    pub(super) fn backup_path(mut self) -> Option<PathBuf> {
        let mut backup = self.backup.take()?;
        backup.cleanup = false;
        Some(self.target.path.with_file_name(&backup.name))
    }

    pub(super) fn keep_backup(&mut self) {
        if let Some(backup) = &mut self.backup {
            backup.cleanup = false;
        }
    }

    pub(super) fn still_installed(&self) -> bool {
        self.target.read().is_ok_and(|current| {
            current.is_some_and(|snapshot| {
                snapshot.identity == self.identity && self.target.name_matches(Some(&snapshot))
            })
        })
    }

    pub(super) fn rollback(&mut self) -> Result<bool> {
        if !self.still_installed() {
            self.keep_backup();
            return Ok(false);
        }
        let rollback = match &self.restore {
            Some(restore) => at::renameat(
                &self.target.dir,
                &restore.name,
                &self.target.dir,
                self.target.name,
            ),
            None => at::unlinkat(&self.target.dir, self.target.name, AtFlags::empty()),
        };
        if let Err(error) = rollback {
            if let Some(restore) = &mut self.restore {
                restore.cleanup = false;
                if let Some(backup) = &mut self.backup {
                    backup.cleanup = false;
                }
                bail!(
                    "could not restore the original ({error}). Recovery copy at {}",
                    self.target.path.with_file_name(&restore.name).display()
                );
            }
            return Err(error.into());
        }
        self.backup.take();
        self.target.dir.sync_all()?;
        Ok(true)
    }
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
            let result = write_config(&path, Some(ORIGINAL), NEW, |stage| {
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
    fn replacement_during_final_verification_leaves_the_new_inode_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vivarium.toml");
        let replacement = dir.path().join("replacement");
        fs::write(&path, ORIGINAL).unwrap();
        fs::write(&replacement, ORIGINAL).unwrap();
        let inode = fs::metadata(&replacement).unwrap().ino();
        let result = write_config(&path, Some(ORIGINAL), NEW, |stage| {
            if stage == Stage::Verify {
                let other_writer = open_directory(dir.path(), false)?;
                assert_eq!(
                    at::flock(&other_writer, FlockOperation::NonBlockingLockExclusive),
                    Err(Errno::WOULDBLOCK)
                );
                fs::rename(&replacement, &path)?;
            }
            Ok(())
        });
        assert!(result.unwrap_err().to_string().contains("the file changed"));
        assert_eq!(fs::read_to_string(&path).unwrap(), ORIGINAL);
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn rename_and_backup_stay_in_the_open_directory_after_a_symlink_swap() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("config");
        let moved = root.path().join("original-config");
        let other = root.path().join("other");
        fs::create_dir(&parent).unwrap();
        fs::create_dir(&other).unwrap();
        let path = parent.join("vivarium.toml");
        let unrelated = other.join("vivarium.toml");
        fs::write(&path, ORIGINAL).unwrap();
        fs::write(&unrelated, ORIGINAL).unwrap();

        let saved = write_config(&path, Some(ORIGINAL), NEW, |stage| {
            if stage == Stage::Rename {
                fs::rename(&parent, &moved)?;
                symlink(&other, &parent)?;
            }
            Ok(())
        })
        .unwrap();

        let Saved::Written {
            backup: Some(backup),
        } = saved
        else {
            panic!("expected a backup");
        };
        assert_eq!(fs::read_to_string(&unrelated).unwrap(), ORIGINAL);
        assert_eq!(fs::read_dir(other).unwrap().count(), 1);
        assert_eq!(
            fs::read_to_string(moved.join("vivarium.toml")).unwrap(),
            NEW
        );
        assert_eq!(
            fs::read_to_string(moved.join(backup.file_name().unwrap())).unwrap(),
            ORIGINAL
        );
        assert!(config(&path, Some(ORIGINAL), NEW).is_err());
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
