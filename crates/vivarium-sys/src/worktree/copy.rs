//! Git/copy primitives for worktrees (leaf module: no sibling imports).

use std::ffi::OsStr;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};

use vivarium_core::PlatformError;

use crate::{checked, io_error, other, random_hex, GIT_METADATA_TIMEOUT, GIT_WORKTREE_TIMEOUT};

use super::sync_path;

pub(super) struct Scratch(pub(super) PathBuf);

impl Scratch {
    pub(super) fn new(parent: &Path) -> Result<Self, PlatformError> {
        let path = parent.join(format!("vivarium-tmp-{}", random_hex()?));
        DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|e| io_error(&path, e))?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
pub(super) fn git(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir);
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_PREFIX",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

pub(super) fn index_git(dir: &Path, index: &Path) -> Command {
    let mut cmd = git(dir);
    cmd.env("GIT_INDEX_FILE", index);
    cmd
}

pub(super) fn text(cmd: &mut Command) -> Result<String, PlatformError> {
    git_text(checked(cmd, GIT_METADATA_TIMEOUT)?)
}

pub(super) fn git_text(output: Output) -> Result<String, PlatformError> {
    String::from_utf8(output.stdout)
        .map(|text| text.trim().to_owned())
        .map_err(other)
}

pub(super) fn output_path(cmd: &mut Command) -> Result<PathBuf, PlatformError> {
    let output = checked(cmd, GIT_METADATA_TIMEOUT)?;
    let path = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
    Ok(PathBuf::from(OsStr::from_bytes(path)))
}

pub(super) fn checked_worktree(cmd: &mut Command) -> Result<Output, PlatformError> {
    checked(cmd, GIT_WORKTREE_TIMEOUT)
}

pub(super) fn listed_untracked(
    root: &Path,
    paths: &[String],
) -> Result<Vec<PathBuf>, PlatformError> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    for path in paths {
        safe_relative(Path::new(path))?;
    }
    let bytes = checked_worktree(
        git(root)
            .args(["--literal-pathspecs", "ls-files", "--others", "-z", "--"])
            .args(paths),
    )?
    .stdout;
    nul_fields(&bytes)
        .map(|bytes| {
            let path = PathBuf::from(OsStr::from_bytes(bytes));
            safe_relative(&path)?;
            let full = root.join(&path);
            let meta = fs::symlink_metadata(&full).map_err(|err| io_error(&full, err))?;
            if !meta.is_file() && !meta.file_type().is_symlink() {
                return Err(other(format!(
                    "unsupported untracked file {}",
                    path.display()
                )));
            }
            let parent = full
                .parent()
                .ok_or_else(|| other("untracked file has no parent"))?;
            if parent.canonicalize().map_err(|e| io_error(parent, e))? != parent {
                return Err(other(format!(
                    "untracked path crosses a symlink: {}",
                    path.display()
                )));
            }
            Ok(path)
        })
        .collect()
}

pub(super) fn nul_fields(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty())
}

pub(super) fn safe_relative(path: &Path) -> Result<(), PlatformError> {
    if path.as_os_str().is_empty() || path.components().any(|piece| {
        !matches!(piece, Component::Normal(name) if name != ".git" && name != ".vivarium")
    }) {
        return Err(other(format!("invalid untracked path {}", path.display())));
    }
    Ok(())
}

pub(super) fn ensure_dirs(root: &Path, relative: &Path) -> Result<PathBuf, PlatformError> {
    let mut current = root.to_owned();
    for name in relative.components() {
        current.push(name);
        match fs::create_dir(&current) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                if !fs::symlink_metadata(&current)
                    .map_err(|e| io_error(&current, e))?
                    .is_dir()
                {
                    return Err(other(format!(
                        "expected directory at {}",
                        current.display()
                    )));
                }
            }
            Err(err) => return Err(io_error(&current, err)),
        }
    }
    Ok(current)
}

pub(super) fn copy_file(
    root: &Path,
    worktree: &Path,
    relative: &Path,
) -> Result<(), PlatformError> {
    let src = root.join(relative);
    let dst = worktree.join(relative);
    let parent = relative
        .parent()
        .ok_or_else(|| other("missing untracked parent"))?;
    let dir = ensure_dirs(worktree, parent)?;
    match fs::symlink_metadata(&dst) {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            match copy_missing_file(&src, &dst, worktree) {
                Ok(()) => {}
                // An editor can create the path after the existence check.
                Err(PlatformError::Io { path, source })
                    if path == dst && source.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
        Err(err) => return Err(io_error(&dst, err)),
    }
    for parent in dir.ancestors() {
        sync_path(parent)?;
        if parent == worktree {
            break;
        }
    }
    Ok(())
}

pub(super) fn copy_missing_file(
    src: &Path,
    dst: &Path,
    worktree: &Path,
) -> Result<(), PlatformError> {
    let metadata = fs::symlink_metadata(src).map_err(|e| io_error(src, e))?;
    if metadata.file_type().is_symlink() {
        let target = fs::read_link(src).map_err(|e| io_error(src, e))?;
        return symlink(target, dst).map_err(|e| io_error(dst, e));
    }
    let mut src_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(src)
        .map_err(|e| io_error(src, e))?;
    let metadata = src_file.metadata().map_err(|e| io_error(src, e))?;
    if !metadata.is_file() {
        return Err(other(format!(
            "unsupported untracked file {}",
            src.display()
        )));
    }
    // Stage outside the checkout. Publish only a complete file, without
    // replacing a destination created by the agent in the meantime.
    let scratch = Scratch::new(worktree.parent().expect("linked worktree has a parent"))?;
    let staged = scratch.0.join("untracked");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staged)
        .map_err(|e| io_error(&staged, e))?;
    io::copy(&mut src_file, &mut file)
        .and_then(|_| file.set_permissions(metadata.permissions()))
        .and_then(|()| file.sync_all())
        .map_err(|e| io_error(&staged, e))?;
    fs::hard_link(staged, dst).map_err(|e| io_error(dst, e))
}
