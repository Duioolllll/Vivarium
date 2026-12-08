//! Linux/WSL2 implementation of Vivarium's host operations.

pub mod cgroup;
pub mod doctor;
pub mod ownership;
pub mod procfs;
pub mod tmux;
pub mod worktree;

pub use platform::LinuxPlatform;
pub use tmux::pane_entrypoint;

mod platform;

use serde::{de::DeserializeOwned, Serialize};
use std::fmt::Display;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use vivarium_core::{AgentId, PlatformError};

pub(crate) fn io_error(path: &Path, source: io::Error) -> PlatformError {
    PlatformError::Io {
        path: path.to_owned(),
        source,
    }
}

pub(crate) fn other(message: impl Display) -> PlatformError {
    PlatformError::Other(message.to_string())
}

pub(crate) fn unavailable(message: impl Display) -> PlatformError {
    PlatformError::Unavailable(message.to_string())
}

pub(crate) fn uid() -> u32 {
    // SAFETY: geteuid reads only the effective user ID of the calling process.
    unsafe { libc::geteuid() }
}

pub(crate) fn validate_id(id: &AgentId) -> Result<(), PlatformError> {
    if !id.0.is_empty()
        && id.0.len() <= 48
        && id.0.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .0
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        Ok(())
    } else {
        Err(other(format!("invalid agent ID {id:?}")))
    }
}

pub(crate) fn checked(cmd: &mut Command) -> Result<Output, PlatformError> {
    let path = Path::new(cmd.get_program()).to_path_buf();
    let output = cmd.output().map_err(|e| io_error(&path, e))?;
    if output.status.success() {
        Ok(output)
    } else {
        let error = String::from_utf8_lossy(&output.stderr);
        Err(other(format!(
            "{} exited with {}: {}",
            path.display(),
            output.status,
            error.trim()
        )))
    }
}

pub(crate) fn private_dir(path: &Path, create: bool) -> Result<PathBuf, PlatformError> {
    if create {
        match DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(io_error(path, e)),
        }
    }
    let metadata = fs::symlink_metadata(path).map_err(|e| io_error(path, e))?;
    if !metadata.is_dir() || metadata.uid() != uid() || metadata.mode() & 0o077 != 0 {
        return Err(other(format!(
            "expected an owned directory with mode 0700 at {}",
            path.display()
        )));
    }
    fs::canonicalize(path).map_err(|e| io_error(path, e))
}

pub(crate) fn random_hex() -> Result<String, PlatformError> {
    let path = Path::new("/dev/urandom");
    let mut random = [0u8; 16];
    File::open(path)
        .and_then(|mut file| file.read_exact(&mut random))
        .map_err(|e| io_error(path, e))?;
    Ok(random.iter().map(|byte| format!("{byte:02x}")).collect())
}

pub(crate) fn lock(path: &Path) -> Result<File, PlatformError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| io_error(path, e))?;
    loop {
        // SAFETY: flock operates on the open descriptor; closing it releases the lock.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(file);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(io_error(path, error));
        }
    }
}

pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), PlatformError> {
    let tmp = path.with_extension(random_hex()?);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| io_error(&tmp, e))?;
    let result = (|| {
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(|e| io_error(&tmp, e))?;
        fs::rename(&tmp, path).map_err(|e| io_error(path, e))?;
        if let Some(parent) = path.parent() {
            File::open(parent)
                .and_then(|dir| dir.sync_all())
                .map_err(|e| io_error(parent, e))?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

pub(crate) fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), PlatformError> {
    let bytes = serde_json::to_vec(value).map_err(other)?;
    atomic_write(path, &bytes)
}

pub(crate) fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T, PlatformError> {
    let bytes = fs::read(path).map_err(|e| io_error(path, e))?;
    serde_json::from_slice(&bytes).map_err(|e| other(format!("{}: {e}", path.display())))
}
