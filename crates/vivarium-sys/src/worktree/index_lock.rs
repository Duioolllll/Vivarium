//! Index-lock ownership protocol and the managed-worktree handle.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use vivarium_core::{AgentId, PlatformError};

use crate::{
    io_error, lock_with_timeout, other, ownership, procfs, random_hex, read_json, validate_id,
    write_json,
};

use super::{git, output_path, text};

const INDEX_LOCK_TIMEOUT: Duration = Duration::from_secs(2);
const INDEX_LOCK_RETRY: Duration = Duration::from_millis(25);
const CHECKPOINT_LOCK_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) struct Managed {
    pub(super) path: PathBuf,
    pub(super) gitdir: PathBuf,
}

impl Managed {
    pub(super) fn restore_stage(&self, saved: u64) -> PathBuf {
        self.gitdir.join(format!("vivarium-restore-{saved}.index"))
    }

    pub(super) fn lock_checkpoints(&self) -> Result<File, PlatformError> {
        lock_with_timeout(
            &self.gitdir.join("vivarium-checkpoints.lock"),
            CHECKPOINT_LOCK_TIMEOUT,
        )
    }

    pub(super) fn open(path: &Path, agent: &AgentId) -> Result<Self, PlatformError> {
        validate_id(agent)?;
        let path = fs::canonicalize(path).map_err(|e| io_error(path, e))?;
        if !path.ends_with(Path::new(".vivarium/worktrees").join(&agent.0))
            || output_path(git(&path).args(["rev-parse", "--show-toplevel"]))? != path
            || text(git(&path).args(["symbolic-ref", "HEAD"]))?
                != format!("refs/heads/vivarium/{agent}")
        {
            return Err(other("expected the agent's Vivarium worktree and branch"));
        }
        let gitdir = output_path(git(&path).args(["rev-parse", "--absolute-git-dir"]))?;
        let dot_git = path.join(".git");
        if !fs::symlink_metadata(&dot_git).is_ok_and(|meta| meta.is_file()) || gitdir == dot_git {
            return Err(other("expected a linked worktree"));
        }
        Ok(Self { path, gitdir })
    }
}
pub(super) struct IndexLock {
    pub(super) path: PathBuf,
    pub(super) marker: PathBuf,
    pub(super) staged: PathBuf,
    pub(super) file: File,
    pub(super) release_on_drop: bool,
    pub(super) checkpoints: File,
}

#[derive(Deserialize, Serialize)]
pub(super) struct IndexOwner {
    pub(super) pid: u32,
    pub(super) start_ticks: u64,
    pub(super) boot_id: String,
    pub(super) lock: LockIdentity,
    #[serde(default)]
    pub(super) staging_id: Option<String>,
}

#[derive(Deserialize, PartialEq, Serialize)]
pub(super) struct LockIdentity {
    pub(super) dev: u64,
    pub(super) ino: u64,
    pub(super) ctime_ns: i128,
}

impl From<&fs::Metadata> for LockIdentity {
    fn from(meta: &fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            ctime_ns: i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()),
        }
    }
}

impl IndexLock {
    pub(super) fn take(worktree: &Managed) -> Result<Self, PlatformError> {
        Self::take_with_timeout(worktree, INDEX_LOCK_TIMEOUT)
    }

    pub(super) fn take_with_timeout(
        worktree: &Managed,
        timeout: Duration,
    ) -> Result<Self, PlatformError> {
        let checkpoints = worktree.lock_checkpoints()?;
        let path = worktree.gitdir.join("index.lock");
        let marker = worktree.gitdir.join("vivarium-index.owner");
        let boot_id = ownership::boot_id()?;
        recover_index_lock(&path, &marker, &boot_id)?;
        let contended = || {
            other(format!(
                "index lock at {} may belong to another git process",
                path.display()
            ))
        };
        // A live or unreadable owner record must not be overwritten.
        match fs::symlink_metadata(&marker) {
            Ok(_) => return Err(contended()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(io_error(&marker, err)),
        }
        let pid = std::process::id();
        let start_ticks = procfs::process(pid)?
            .ok_or_else(|| other("cannot identify the checkpoint process"))?
            .start_ticks;
        let (file, staged) = stage_index_lock(&marker, pid, start_ticks, boot_id)?;
        let started = Instant::now();
        let publish = loop {
            // A hard link publishes the recorded inode without replacing Git's lock.
            match fs::hard_link(&staged, &path) {
                Ok(()) => break Ok(()),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    let remaining = timeout.saturating_sub(started.elapsed());
                    if remaining.is_zero() {
                        break Err(contended());
                    }
                    std::thread::sleep(remaining.min(INDEX_LOCK_RETRY));
                }
                Err(err) => break Err(io_error(&path, err)),
            }
        };
        if let Err(err) = publish {
            finish_index_unlock(&marker, Some(&staged))?;
            return Err(err);
        }
        Ok(Self {
            path,
            marker,
            staged,
            file,
            release_on_drop: true,
            checkpoints,
        })
    }

    pub(super) fn verify_path(&self) -> Result<(), PlatformError> {
        let held = self.file.metadata().map_err(|e| io_error(&self.path, e))?;
        match fs::symlink_metadata(&self.path) {
            Ok(meta) if meta.is_file() && LockIdentity::from(&held) == (&meta).into() => Ok(()),
            Err(err) if err.kind() != io::ErrorKind::NotFound => Err(io_error(&self.path, err)),
            _ => Err(other(format!(
                "index lock at {} was removed or replaced",
                self.path.display()
            ))),
        }
    }

    pub(super) fn install(&self, worktree: &Managed, staged: &Path) -> Result<(), PlatformError> {
        self.verify_path()?;
        let index = worktree.gitdir.join("index");
        fs::rename(staged, &index).map_err(|e| io_error(&index, e))
    }

    pub(super) fn remove(&self) -> Result<(), PlatformError> {
        self.verify_path()?;
        fs::remove_file(&self.path).map_err(|e| io_error(&self.path, e))?;
        finish_index_unlock(&self.marker, Some(&self.staged))
    }

    pub(super) fn release(mut self) -> Result<(), PlatformError> {
        self.release_on_drop = false;
        self.remove()
    }
}

impl Drop for IndexLock {
    fn drop(&mut self) {
        if self.release_on_drop {
            let _ = self.remove();
        }
    }
}

pub(super) fn sync_path(path: &Path) -> Result<(), PlatformError> {
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(|err| io_error(path, err))
}

pub(super) fn staged_index_path(marker: &Path, id: &str) -> PathBuf {
    marker.with_file_name(format!("vivarium-index-{id}.stage"))
}

pub(super) fn stage_index_lock(
    marker: &Path,
    pid: u32,
    start_ticks: u64,
    boot_id: String,
) -> Result<(File, PathBuf), PlatformError> {
    let id = random_hex()?;
    let staged = staged_index_path(marker, &id);
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staged)
        .map_err(|err| io_error(&staged, err))?;
    let record = (|| {
        file.sync_all().map_err(|err| io_error(&staged, err))?;
        let metadata = file.metadata().map_err(|err| io_error(&staged, err))?;
        write_json(
            marker,
            &IndexOwner {
                pid,
                start_ticks,
                boot_id,
                lock: (&metadata).into(),
                staging_id: Some(id),
            },
        )
    })();
    if let Err(err) = record {
        let _ = finish_index_unlock(marker, Some(&staged));
        return Err(err);
    }
    Ok((file, staged))
}

pub(super) fn finish_index_unlock(
    marker: &Path,
    staged: Option<&Path>,
) -> Result<(), PlatformError> {
    let dir = marker.parent().expect("marker in git directory");
    // Make removal of the lock durable before removing its recovery record.
    sync_path(dir)?;
    if let Some(staged) = staged {
        match fs::remove_file(staged) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(io_error(staged, err)),
        }
    }
    match fs::remove_file(marker) {
        Ok(()) => sync_path(dir),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(io_error(marker, err)),
    }
}

// The checkpoint flock must be held while checking the marker and lock.
pub(super) fn recover_index_lock(
    path: &Path,
    marker: &Path,
    boot_id: &str,
) -> Result<(), PlatformError> {
    let owner: IndexOwner = match read_json(marker) {
        Ok(owner) => owner,
        Err(PlatformError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            return Ok(());
        }
        // An unreadable identity cannot prove that the lock is ours.
        Err(PlatformError::Other(_)) => return Ok(()),
        Err(err) => return Err(err),
    };
    if owner.boot_id == boot_id
        && procfs::process(owner.pid)?
            .is_some_and(|p| p.start_ticks == owner.start_ticks && p.live())
    {
        return Ok(());
    }
    let staged = if let Some(id) = owner.staging_id.as_deref() {
        if id.len() != 32 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(other("invalid staged index lock identity"));
        }
        let staged = staged_index_path(marker, id);
        match fs::symlink_metadata(&staged) {
            Ok(meta)
                if meta.is_file()
                    && meta.dev() == owner.lock.dev
                    && meta.ino() == owner.lock.ino =>
            {
                Some((staged, LockIdentity::from(&meta)))
            }
            Ok(_) => None,
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(io_error(&staged, err)),
        }
    } else {
        None
    };
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            let identity = LockIdentity::from(&meta);
            // Linking changes ctime. The retained private link keeps the recorded
            // inode allocated and provides its current identity for comparison.
            let expected = if owner.staging_id.is_none() {
                Some(&owner.lock)
            } else {
                staged.as_ref().map(|(_, identity)| identity)
            };
            if meta.is_file() && expected == Some(&identity) {
                fs::remove_file(path).map_err(|err| io_error(path, err))?;
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(io_error(path, err)),
    }
    finish_index_unlock(marker, staged.as_ref().map(|(path, _)| path.as_path()))
}
