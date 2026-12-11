//! Linux/WSL2 implementation of Vivarium's host operations.

pub mod backend;
pub mod cgroup;
pub mod doctor;
pub mod ownership;
pub mod procfs;
pub mod spawn;
pub mod supervise;
pub mod tmux;
pub mod worktree;

pub use backend::adapter::CorePlatformAdapter;
pub use platform::LinuxBackend;
pub use tmux::pane_entrypoint;

/// v0.1 surface name for the Linux backend behind the core adapter.
pub type LinuxPlatform = CorePlatformAdapter<LinuxBackend>;

mod platform;

use serde::{de::DeserializeOwned, Serialize};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fmt::Display;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use vivarium_core::{AgentId, PlatformError};

pub const GIT_METADATA_TIMEOUT: Duration = Duration::from_secs(30);
pub const TMUX_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const GIT_WORKTREE_TIMEOUT: Duration = Duration::from_secs(120);
pub(crate) const SYSTEMD_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_COMMAND_OUTPUT: usize = 16 * 1024 * 1024;
const COMMAND_POLL_INTERVAL: Duration = Duration::from_millis(10);
const COMMAND_REAP_TIMEOUT: Duration = Duration::from_millis(250);
const DEFERRED_REAP_BATCH: usize = 64;
static UNREAPED_COMMANDS: Mutex<VecDeque<Child>> = Mutex::new(VecDeque::new());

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

/// Effective UID of the calling process.
pub fn current_uid() -> u32 {
    uid()
}

/// UID of the process on the other end of a Unix stream socket
/// (`SO_PEERCRED`). `None` when the peer credential cannot be read.
pub fn peer_uid(stream: &std::os::unix::net::UnixStream) -> Option<u32> {
    use std::os::fd::AsRawFd;
    let mut peer = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: peer and length are initialized, writable, and sized
    // for SO_PEERCRED on this socket descriptor.
    unsafe {
        (libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut peer as *mut libc::ucred).cast(),
            &mut length,
        ) == 0)
            .then_some(peer.uid)
    }
}

/// Escape one argv element for `systemd-run`'s environment
/// expansion (the single implementation shared by every launch
/// path, ADDENDUM 2): every literal `$` byte doubles, because
/// systemd collapses `$$` back to `$` when expanding.
pub fn systemd_run_escape(argument: &std::ffi::OsStr) -> OsString {
    let mut escaped = Vec::with_capacity(argument.len() * 2);
    for byte in argument.as_bytes() {
        escaped.push(*byte);
        if *byte == b'$' {
            escaped.push(b'$');
        }
    }
    OsString::from_vec(escaped)
}

/// Escape `argument` for systemd-run, or pass it through unchanged
/// when the host supports `--expand-environment=no` (D95).
pub fn systemd_run_escape_arg(argument: &std::ffi::OsStr, no_expand: bool) -> OsString {
    if no_expand {
        argument.to_owned()
    } else {
        systemd_run_escape(argument)
    }
}

fn parse_systemd_major(output: &str) -> Option<u32> {
    let line = output.lines().next()?;
    let version = line.split_whitespace().nth(1)?;
    let digits: String = version
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

fn expand_supported(major: Option<u32>) -> bool {
    // `--expand-environment` for systemd-run arrived in systemd 254;
    // older (or undetectable) hosts keep the `$$` escaping path.
    major.is_some_and(|major| major >= 254)
}

/// Whether this host's systemd-run accepts `--expand-environment=no`
/// (detected once per process, bounded; failures fall back to the
/// escaping path).
pub fn systemd_run_no_expand_supported() -> bool {
    static CACHE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHE.get_or_init(|| {
        let mut cmd = Command::new("systemd-run");
        cmd.arg("--version");
        match run_bounded(&mut cmd, Duration::from_secs(5)) {
            Ok(output) => expand_supported(parse_systemd_major(&String::from_utf8_lossy(
                &output.stdout,
            ))),
            Err(_) => false,
        }
    })
}

/// Send one small payload plus file descriptors with SCM_RIGHTS.
pub fn send_rights(
    fd: std::os::fd::RawFd,
    rights: &[std::os::fd::RawFd],
    payload: &[u8],
) -> io::Result<()> {
    let mut iov = libc::iovec {
        iov_base: payload.as_ptr().cast_mut().cast::<libc::c_void>(),
        iov_len: payload.len(),
    };
    // SAFETY: CMSG_SPACE is a pure size computation over the count.
    let control_len = unsafe { libc::CMSG_SPACE(std::mem::size_of_val(rights) as u32) } as usize;
    let mut control = vec![0u8; control_len];
    let mut header: libc::msghdr = unsafe { std::mem::zeroed() };
    header.msg_iov = &mut iov;
    header.msg_iovlen = 1;
    header.msg_control = control.as_mut_ptr().cast::<libc::c_void>();
    header.msg_controllen = control.len();
    // SAFETY: header/iov/control describe caller-owned buffers and fds.
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&header);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of_val(rights) as u32) as usize;
        let data = libc::CMSG_DATA(cmsg).cast::<std::os::fd::RawFd>();
        for (index, right) in rights.iter().enumerate() {
            *data.add(index) = *right;
        }
        if libc::sendmsg(fd, &header, 0) == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Receive one payload plus any SCM_RIGHTS descriptors attached to it.
/// Returns (bytes read, received owned descriptors).
pub fn recv_rights(
    fd: std::os::fd::RawFd,
    buffer: &mut [u8],
    max_fds: usize,
) -> io::Result<(usize, Vec<std::os::fd::OwnedFd>)> {
    use std::os::fd::{FromRawFd, OwnedFd};
    let mut iov = libc::iovec {
        iov_base: buffer.as_mut_ptr().cast::<libc::c_void>(),
        iov_len: buffer.len(),
    };
    // SAFETY: CMSG_SPACE is a pure size computation over the count.
    let control_len =
        unsafe { libc::CMSG_SPACE((max_fds * std::mem::size_of::<std::os::fd::RawFd>()) as u32) }
            as usize;
    let mut control = vec![0u8; control_len];
    let mut header: libc::msghdr = unsafe { std::mem::zeroed() };
    header.msg_iov = &mut iov;
    header.msg_iovlen = 1;
    header.msg_control = control.as_mut_ptr().cast::<libc::c_void>();
    header.msg_controllen = control.len();
    // SAFETY: header/iov/control describe caller-owned buffers; any
    // received descriptors become OwnedFd and close on drop.
    let received = unsafe { libc::recvmsg(fd, &mut header, 0) };
    if received == -1 {
        return Err(io::Error::last_os_error());
    }
    let mut fds = Vec::new();
    // SAFETY: kernel-filled control buffer; walk CMSG headers only.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&header);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let count = ((*cmsg).cmsg_len - libc::CMSG_LEN(0) as usize)
                    / std::mem::size_of::<std::os::fd::RawFd>();
                let data = libc::CMSG_DATA(cmsg).cast::<std::os::fd::RawFd>();
                for index in 0..count {
                    fds.push(OwnedFd::from_raw_fd(*data.add(index)));
                }
            }
            cmsg = libc::CMSG_NXTHDR(&header, cmsg);
        }
    }
    Ok((received as usize, fds))
}

/// Poll one descriptor for readability/hangup. Returns whether any
/// event fired; an interrupted poll reports `false` (matching the
/// daemon RPC loop's previous inline behaviour).
pub fn wait_readable(fd: std::os::fd::RawFd, timeout_ms: i32) -> io::Result<bool> {
    let mut pollfd = libc::pollfd {
        fd,
        events: libc::POLLIN | libc::POLLRDHUP,
        revents: 0,
    };
    // SAFETY: pollfd points to one initialized descriptor, valid for this call.
    if unsafe { libc::poll(&mut pollfd, 1, timeout_ms) } < 0 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
    Ok(pollfd.revents != 0)
}

/// Try to take an exclusive non-blocking `flock` on an open file.
pub fn try_flock(file: &File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // SAFETY: flock operates on the open descriptor; closing it releases the lock.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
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
    command_output(cmd, timeout, &[], true)
}

/// Poll helpers that could not be reaped within their command deadlines.
/// Skip the pass if another caller is already accessing the queue.
pub fn reap_deferred_commands() {
    if let Ok(mut children) = UNREAPED_COMMANDS.try_lock() {
        for _ in 0..children.len().min(DEFERRED_REAP_BATCH) {
            let mut child = children.pop_front().unwrap();
            match child.try_wait() {
                Ok(Some(_)) => {}
                Err(err) if err.raw_os_error() == Some(libc::ECHILD) => {}
                _ => children.push_back(child),
            }
        }
    }
}

/// Wait for the launcher of an intentionally detached service. Its
/// descendants must never inherit capture pipes from Vivarium.
pub(crate) fn checked_detached(cmd: &mut Command, timeout: Duration) -> Result<(), PlatformError> {
    let path = PathBuf::from(cmd.get_program());
    let output = command_output(cmd, timeout, &[], false)?;
    require_success(&path, output).map(|_| ())
}

fn command_output(
    cmd: &mut Command,
    timeout: Duration,
    input: &[u8],
    capture: bool,
) -> Result<Output, PlatformError> {
    reap_deferred_commands();
    let program = PathBuf::from(cmd.get_program());
    let started = Instant::now();
    let mut child = cmd
        .process_group(0)
        .stdin(if input.is_empty() {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stdout(if capture {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(if capture {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .spawn()
        .map_err(|err| io_error(&program, err))?;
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
            // Keep the group leader unreaped until capture and any cleanup
            // have completed. A helper may still own one of these pipes.
            if stdout.is_none() && stderr.is_none() && stdin.is_none() {
                if let Some(success) =
                    command_exited(&child).map_err(|err| io_error(&program, err))?
                {
                    if success && !remaining.is_empty() {
                        return Err(io_error(
                            &program,
                            input_error.unwrap_or_else(|| io::ErrorKind::BrokenPipe.into()),
                        ));
                    }
                    return Ok((success, output, errors));
                }
            }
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
    })();
    match &result {
        Ok((true, _, _)) => {}
        // If another waiter already reaped the child, the PID is unsafe.
        Err(PlatformError::Io { source, .. }) if source.raw_os_error() == Some(libc::ECHILD) => {}
        _ => terminate_command(&mut child),
    }
    let status = match reap_child(&mut child, COMMAND_REAP_TIMEOUT) {
        Ok(Some(status)) => Ok(status),
        Err(err) => Err(io_error(&program, err)),
        Ok(None) => {
            let pid = child.id();
            // Defer reaping until any pending kernel operation finishes.
            // The capture descriptors have already been closed.
            UNREAPED_COMMANDS.lock().unwrap().push_back(child);
            let detail = result
                .err()
                .map_or_else(String::new, |err| format!("{err}. "));
            return Err(other(format!(
                "{detail}{} PID {pid} could not be reaped within {COMMAND_REAP_TIMEOUT:?}",
                program.display()
            )));
        }
    };
    let (_, stdout, stderr) = result?;
    Ok(Output {
        status: status?,
        stdout,
        stderr,
    })
}

fn reap_child(child: &mut Child, timeout: Duration) -> io::Result<Option<ExitStatus>> {
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(None) => {}
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Ok(None);
        }
        std::thread::sleep(COMMAND_POLL_INTERVAL.min(remaining));
    }
}

fn command_exited(child: &Child) -> io::Result<Option<bool>> {
    // SAFETY: info is writable and waitid observes only this child. WNOWAIT
    // leaves its exit status to be collected by Child::try_wait.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        if libc::waitid(
            libc::P_PID,
            child.id(),
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        ) == -1
        {
            let error = io::Error::last_os_error();
            return if error.kind() == io::ErrorKind::Interrupted {
                Ok(None)
            } else {
                Err(error)
            };
        }
        Ok((info.si_pid() != 0).then(|| info.si_code == libc::CLD_EXITED && info.si_status() == 0))
    }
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
    // still holds its PID. Signal only that group or our direct child.
    if unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) } == -1 {
        let _ = child.kill();
    }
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
    let output = command_output(cmd, timeout, input, true)?;
    require_success(&path, output)
}

fn require_success(path: &Path, output: Output) -> Result<Output, PlatformError> {
    if output.status.success() {
        Ok(output)
    } else {
        let error = String::from_utf8_lossy(&output.stderr);
        let message = format!("{} exited with {}", path.display(), output.status);
        let error = error.trim();
        Err(other(if error.is_empty() {
            message
        } else {
            format!("{message}: {error}")
        }))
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

fn random_bytes_vec(bytes: usize) -> Result<Vec<u8>, PlatformError> {
    let path = Path::new("/dev/urandom");
    let mut random = vec![0u8; bytes];
    File::open(path)
        .and_then(|mut file| file.read_exact(&mut random))
        .map_err(|e| io_error(path, e))?;
    Ok(random)
}

/// Shared random bytes for daemon/cli callers (single entropy source;
/// keeps each caller's byte length, error mapping stays call-site).
pub fn random_bytes(bytes: usize) -> Result<Vec<u8>, PlatformError> {
    random_bytes_vec(bytes)
}

/// Shared random lowercase hex for daemon/cli callers.
pub fn random_hex_bytes(bytes: usize) -> Result<String, PlatformError> {
    Ok(random_bytes_vec(bytes)?
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

pub(crate) fn random_hex() -> Result<String, PlatformError> {
    random_hex_bytes(16)
}

pub(crate) fn lock(path: &Path) -> Result<File, PlatformError> {
    acquire_lock(path, None)
}

pub(crate) fn lock_with_timeout(path: &Path, timeout: Duration) -> Result<File, PlatformError> {
    acquire_lock(path, Some(timeout))
}

fn acquire_lock(path: &Path, timeout: Option<Duration>) -> Result<File, PlatformError> {
    let started = Instant::now();
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| io_error(path, e))?;
    let operation = if timeout.is_some() {
        libc::LOCK_EX | libc::LOCK_NB
    } else {
        libc::LOCK_EX
    };
    loop {
        // SAFETY: flock operates on the open descriptor; closing it releases the lock.
        if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
            return Ok(file);
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            // A signal interrupting flock(2) says nothing about lock
            // availability; retry is the idiomatic handling. The
            // deadline below is still enforced on the WouldBlock path.
            continue;
        }
        if !(timeout.is_some() && error.kind() == io::ErrorKind::WouldBlock) {
            return Err(io_error(path, error));
        }
        if let Some(timeout) = timeout {
            let remaining = timeout.saturating_sub(started.elapsed());
            std::thread::sleep(remaining.min(Duration::from_millis(25)));
            if started.elapsed() >= timeout {
                return Err(other(format!(
                    "timed out after {timeout:?} acquiring lock at {}",
                    path.display()
                )));
            }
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
                    r#"trap '' TERM; sleep 30 & printf '%s\n' "$$" "$!" > "$1"; wait"#,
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
        assert_group_stopped(&pids);
    }

    #[test]
    fn reaping_a_still_live_child_has_a_deadline() {
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let started = Instant::now();
        let result = reap_child(&mut child, Duration::from_millis(30));
        let elapsed = started.elapsed();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(result.unwrap().is_none());
        assert!(elapsed >= Duration::from_millis(30));
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    }

    #[test]
    fn deferred_reap_keeps_live_children_and_drains_exited_children() {
        let mut child = Command::new("cat").stdin(Stdio::piped()).spawn().unwrap();
        let input = child.stdin.take().unwrap();
        let pid = child.id();
        UNREAPED_COMMANDS.lock().unwrap().push_back(child);
        reap_deferred_commands();
        assert!(UNREAPED_COMMANDS
            .lock()
            .unwrap()
            .iter()
            .any(|child| child.id() == pid));

        drop(input);
        let deadline = Instant::now() + Duration::from_secs(2);
        while procfs::process(pid).unwrap().is_some() {
            assert!(Instant::now() < deadline, "deferred child was not reaped");
            reap_deferred_commands();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn assert_group_stopped(pids: &[u32]) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while pids
            .iter()
            .any(|&pid| procfs::process(pid).unwrap().is_some_and(|p| p.live()))
        {
            assert!(Instant::now() < deadline, "command group is still running");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn deadline_kills_helper_holding_a_pipe_after_leader_exits() {
        let dir = tempfile::tempdir().unwrap();
        let pid = dir.path().join("pid");
        let error = run_bounded(
            Command::new("sh")
                .args(["-c", r#"sleep 30 & printf '%s\n' "$!" > "$1""#, "sh"])
                .arg(&pid),
            Duration::from_millis(250),
        )
        .unwrap_err();
        assert!(error.to_string().contains("timed out"), "{error}");
        assert_group_stopped(&[fs::read_to_string(pid).unwrap().trim().parse().unwrap()]);
    }

    #[test]
    fn output_limit_kills_helper_writing_after_leader_exits() {
        let dir = tempfile::tempdir().unwrap();
        let pid = dir.path().join("pid");
        let error = run_bounded(
            Command::new("sh")
                .args([
                    "-c",
                    r#"sh -c '
                        printf "%s\n" "$$" > "$2"
                        while [ -e "/proc/$1/stat" ] && [ "$(cut -d " " -f 3 "/proc/$1/stat")" != Z ]; do
                            sleep 0.01
                        done
                        exec yes
                    ' helper "$$" "$1" &"#,
                    "sh",
                ])
                .arg(&pid),
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(error.to_string().contains("output exceeded"), "{error}");
        assert_group_stopped(&[fs::read_to_string(pid).unwrap().trim().parse().unwrap()]);
    }

    #[test]
    fn flock_acquisition_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resource.lock");
        let guard = lock_with_timeout(&path, Duration::ZERO).unwrap();
        let started = Instant::now();
        let error = lock_with_timeout(&path, Duration::from_millis(50)).unwrap_err();
        assert!(
            error.to_string().contains("timed out after 50ms"),
            "{error}"
        );
        assert!(started.elapsed() >= Duration::from_millis(50));
        assert!(started.elapsed() < Duration::from_secs(2));
        drop(guard);
        // Bounded wait for release, not a zero-timeout try: a sibling
        // test thread spawning a process (fork+exec) briefly holds a
        // duplicate of every open fd, including this lock's open file
        // description, so the flock can outlive drop(guard) until that
        // child execs or exits. Zero timeout flakes on that window
        // under load (3/100 parallel command_tests runs reproduced
        // "timed out after 0ns" here); 1s absorbs the fork/exec gap
        // while still failing if the lock were never released.
        lock_with_timeout(&path, Duration::from_secs(1)).unwrap();
    }

    #[test]
    fn random_hex_pins_length_and_alphabet() {
        // Pins the shared format callers rely on (e.g. the CLI
        // idempotency key): random_hex() is random_hex_bytes(16),
        // i.e. 32 lowercase hex chars.
        for bytes in [0usize, 1, 16, 32] {
            let hex = random_hex_bytes(bytes).unwrap();
            assert_eq!(hex.len(), bytes * 2);
            assert!(
                hex.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                "{hex}"
            );
        }
        let hex = random_hex().unwrap();
        assert_eq!(hex.len(), 32);
        assert!(hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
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

    #[test]
    fn systemd_major_version_parsing() {
        assert_eq!(
            parse_systemd_major("systemd 259 (259.9-0ubuntu0.1)\n"),
            Some(259)
        );
        assert_eq!(parse_systemd_major("systemd 254 (254.1)"), Some(254));
        assert_eq!(parse_systemd_major("systemd 253 (253.5)"), Some(253));
        assert_eq!(parse_systemd_major(""), None);
        assert_eq!(parse_systemd_major("garbage"), None);
        assert_eq!(parse_systemd_major("systemd abc"), None);
    }

    #[test]
    fn systemd_expand_support_threshold() {
        assert!(expand_supported(Some(259)));
        assert!(expand_supported(Some(254)));
        assert!(!expand_supported(Some(253)));
        assert!(!expand_supported(None));
    }

    #[test]
    fn systemd_run_escape_doubles_dollars_and_keeps_non_utf8_bytes() {
        let argument = OsString::from_vec(vec![b'a', b'$', 0xff, b'$', b'$', b'b']);
        let escaped = systemd_run_escape(&argument);
        assert_eq!(
            escaped.as_bytes(),
            &[b'a', b'$', b'$', 0xff, b'$', b'$', b'$', b'$', b'b']
        );
        assert_eq!(systemd_run_escape_arg(&argument, true), argument);
        assert_eq!(systemd_run_escape_arg(&argument, false), escaped);
    }
}
