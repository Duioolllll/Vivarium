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
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};
use vivarium_core::{AgentId, PlatformError};

pub const GIT_METADATA_TIMEOUT: Duration = Duration::from_secs(30);
pub const TMUX_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const GIT_WORKTREE_TIMEOUT: Duration = Duration::from_secs(120);
pub(crate) const SYSTEMD_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_COMMAND_OUTPUT: usize = 16 * 1024 * 1024;
const COMMAND_POLL_INTERVAL: Duration = Duration::from_millis(10);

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

/// Run a non-interactive command with a deadline and capped output per stream.
/// Returns the exit status even when it is unsuccessful.
pub fn run_bounded(cmd: &mut Command, timeout: Duration) -> Result<Output, PlatformError> {
    command_output(cmd, timeout, &[])
}

fn command_output(
    cmd: &mut Command,
    timeout: Duration,
    input: &[u8],
) -> Result<Output, PlatformError> {
    let program = PathBuf::from(cmd.get_program());
    let started = Instant::now();
    let mut child = cmd
        .process_group(0)
        .stdin(if input.is_empty() {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| io_error(&program, err))?;
    let mut reaped = false;
    let result = (|| {
        let mut stdout = child.stdout.take();
        let mut stderr = child.stderr.take();
        let mut stdin = child.stdin.take();
        stdout
            .as_ref()
            .map_or(Ok(()), nonblocking)
            .and_then(|()| stderr.as_ref().map_or(Ok(()), nonblocking))
            .and_then(|()| stdin.as_ref().map_or(Ok(()), nonblocking))
            .map_err(|err| io_error(&program, err))?;

        let mut output = Vec::new();
        let mut errors = Vec::new();
        let mut remaining = input;
        let mut input_error = None;
        let mut status: Option<ExitStatus> = None;
        loop {
            let available = timeout.saturating_sub(started.elapsed());
            if available.is_zero() {
                return Err(other(format!(
                    "{} timed out after {timeout:?}",
                    program.display()
                )));
            }
            let mut progress = capture_chunk(&mut stdout, &mut output, &program)?;
            progress |= capture_chunk(&mut stderr, &mut errors, &program)?;
            if let Some(writer) = &mut stdin {
                match writer.write(remaining) {
                    Ok(0) => input_error = Some(io::ErrorKind::WriteZero.into()),
                    Ok(n) => {
                        remaining = &remaining[n..];
                        progress = true;
                    }
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) => {}
                    Err(err) => input_error = Some(err),
                }
                if remaining.is_empty() || input_error.is_some() {
                    stdin = None;
                }
            }
            if progress {
                continue;
            }
            if let Some(status) = status {
                if status.success() && !remaining.is_empty() {
                    return Err(io_error(
                        &program,
                        input_error.unwrap_or_else(|| io::ErrorKind::BrokenPipe.into()),
                    ));
                }
                return Ok(Output {
                    status,
                    stdout: output,
                    stderr: errors,
                });
            }
            status = child.try_wait().map_err(|err| io_error(&program, err))?;
            reaped = status.is_some();
            if !reaped {
                let mut pipes = [
                    poll_fd(stdout.as_ref(), libc::POLLIN),
                    poll_fd(stderr.as_ref(), libc::POLLIN),
                    poll_fd(stdin.as_ref(), libc::POLLOUT),
                ];
                let millis = available.min(COMMAND_POLL_INTERVAL).as_millis().max(1);
                // SAFETY: the slice contains three initialized poll descriptors.
                if unsafe { libc::poll(pipes.as_mut_ptr(), pipes.len() as _, millis as _) } == -1 {
                    let err = io::Error::last_os_error();
                    if err.kind() != io::ErrorKind::Interrupted {
                        return Err(io_error(&program, err));
                    }
                }
            }
            // Drain data written just before exit. An inherited pipe may
            // stay open in a detached process even after the command exits.
        }
    })();
    if !reaped {
        terminate_command(&mut child);
    }
    result
}

fn nonblocking(pipe: &impl AsRawFd) -> io::Result<()> {
    // SAFETY: the fd is owned by the caller and belongs to one end of a pipe.
    if unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn capture_chunk(
    pipe: &mut Option<impl Read>,
    output: &mut Vec<u8>,
    program: &Path,
) -> Result<bool, PlatformError> {
    let Some(reader) = pipe.as_mut() else {
        return Ok(false);
    };
    let mut chunk = [0; 16 * 1024];
    match reader.read(&mut chunk) {
        Ok(0) => {
            *pipe = None;
            Ok(false)
        }
        Ok(size) if size > MAX_COMMAND_OUTPUT - output.len() => Err(other(format!(
            "{} output exceeded the {MAX_COMMAND_OUTPUT}-byte limit per stream",
            program.display()
        ))),
        Ok(size) => {
            output.extend_from_slice(&chunk[..size]);
            Ok(true)
        }
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(false),
        Err(err) if err.kind() == io::ErrorKind::Interrupted => Ok(true),
        Err(err) => Err(io_error(program, err)),
    }
}

fn poll_fd(pipe: Option<&impl AsRawFd>, events: libc::c_short) -> libc::pollfd {
    libc::pollfd {
        fd: pipe.map_or(-1, AsRawFd::as_raw_fd),
        events,
        revents: 0,
    }
}

fn terminate_command(child: &mut Child) {
    // SAFETY: process_group(0) created this group and the unreaped child
    // still holds its PID. Signal only that group and reap our direct child.
    if unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) } == -1 {
        let _ = child.kill();
    }
    let _ = child.wait();
}

pub(crate) fn checked(cmd: &mut Command, timeout: Duration) -> Result<Output, PlatformError> {
    checked_input(cmd, timeout, &[])
}

pub(crate) fn checked_input(
    cmd: &mut Command,
    timeout: Duration,
    input: &[u8],
) -> Result<Output, PlatformError> {
    let path = Path::new(cmd.get_program()).to_path_buf();
    let output = command_output(cmd, timeout, input)?;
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

#[cfg(test)]
mod command_tests {
    use super::*;

    #[test]
    fn deadline_kills_child_and_grandchild() {
        let dir = tempfile::tempdir().unwrap();
        let pids = dir.path().join("pids");
        let started = Instant::now();
        let error = run_bounded(
            Command::new("sh")
                .args([
                    "-c",
                    r#"sleep 30 & printf '%s\n' "$$" "$!" > "$1"; wait"#,
                    "sh",
                ])
                .arg(&pids),
            Duration::from_millis(200),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("timed out after 200ms"),
            "{error}"
        );
        assert!(started.elapsed() < Duration::from_secs(2));

        let pids: Vec<u32> = fs::read_to_string(pids)
            .unwrap()
            .lines()
            .map(|pid| pid.parse().unwrap())
            .collect();
        assert_eq!(pids.len(), 2);
        let deadline = Instant::now() + Duration::from_millis(500);
        while pids
            .iter()
            .any(|&pid| procfs::process(pid).unwrap().is_some_and(|p| p.live()))
        {
            assert!(Instant::now() < deadline, "command group is still running");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn rejects_oversized_output_on_either_stream() {
        for redirect in ["", ">&2"] {
            let command = format!("head -c {} /dev/zero {redirect}", MAX_COMMAND_OUTPUT + 1);
            let error = run_bounded(
                Command::new("sh").args(["-c", &command]),
                Duration::from_secs(5),
            )
            .unwrap_err();
            assert!(error.to_string().contains("output exceeded"), "{error}");
        }
    }

    #[test]
    fn streams_input_while_capturing_output() {
        let input = vec![b'x'; 256 * 1024];
        let output =
            checked_input(&mut Command::new("cat"), Duration::from_secs(2), &input).unwrap();
        assert_eq!(output.stdout, input);
    }
}
