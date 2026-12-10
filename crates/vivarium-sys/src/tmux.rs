//! Dedicated per-agent tmux servers and the pane supervisor entrypoint.

use serde::{Deserialize, Serialize};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use vivarium_core::{AgentId, PlatformError};

use crate::{
    cgroup, checked, checked_detached, io_error, other, procfs, SYSTEMD_TIMEOUT, TMUX_TIMEOUT,
};

pub const AGENT_ENV: &str = "VIVARIUM_AGENT_ID";
pub const OWNER_ENV: &str = "VIVARIUM_OWNER_TOKEN";
pub(crate) const PREPARING_ENV: &str = "VIVARIUM_PREPARING_TOKEN";
const SOCKET_NAME: &str = "runtime";
const NO_SESSION_BUS: &str = "unix:path=/dev/null/vivarium-session-bus";
pub(crate) const ENTRYPOINT: &str = "--vivarium-pane";
pub(crate) const SPAWN_ENTRYPOINT: &str = "--vivarium-supervise";
pub(crate) const GO: &str = "launch.json";
pub(crate) const STARTED: &str = "started.json";
pub(crate) const EXITED: &str = "exited";
/// Memory events captured before systemd collects the workload cgroup.
pub(crate) const EXIT_MEMORY: &str = "exit-memory.json";
pub(crate) const BOOTSTRAP_ERROR: &str = "bootstrap-error";
pub(crate) const SPAWN_FAILED: &str = "spawn-failed";

pub(crate) fn socket(dir: &Path) -> PathBuf {
    dir.join(format!("tmux-{}", crate::uid())).join(SOCKET_NAME)
}

fn tmux_args() -> [&'static str; 4] {
    ["-L", SOCKET_NAME, "-f", "/dev/null"]
}

fn configure(cmd: &mut Command, dir: &Path) {
    cmd.env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .env("TMUX_TMPDIR", dir)
        .env("DBUS_SESSION_BUS_ADDRESS", NO_SESSION_BUS);
}

pub(crate) fn command(dir: &Path) -> Command {
    let mut cmd = Command::new("tmux");
    cmd.args(tmux_args());
    configure(&mut cmd, dir);
    cmd
}

pub fn unit(agent: &AgentId) -> String {
    format!("agent-{agent}.scope")
}

pub(crate) fn session(agent: &AgentId) -> String {
    format!("agent-{agent}")
}

pub(crate) fn create(
    dir: &Path,
    executable: &Path,
    agent: &AgentId,
    token: &str,
    scoped: bool,
    slice: &str,
) -> Result<String, PlatformError> {
    let mut pane_args = [
        dir.as_os_str().to_owned(),
        executable.as_os_str().to_owned(),
    ];
    let mut cmd = if scoped {
        let mut tmux_tmp = OsString::from("TMUX_TMPDIR=");
        tmux_tmp.push(dir);
        let mut cmd = Command::new("systemd-run");
        cmd.args([
            "--user",
            "--scope",
            "--collect",
            &format!("--slice={slice}"),
            "--property=Delegate=yes",
            "--unit",
            &unit(agent),
            "--",
            "/usr/bin/env",
            "-u",
            "TMUX",
            "-u",
            "TMUX_PANE",
        ])
        .arg(scope_argument(&tmux_tmp))
        .arg(format!("DBUS_SESSION_BUS_ADDRESS={NO_SESSION_BUS}"))
        .arg("tmux")
        .args(tmux_args());
        pane_args = pane_args.map(|arg| scope_argument(&arg));
        cmd
    } else {
        command(dir)
    };
    // Keep the identity visible even while the launcher is creating its socket.
    cmd.env(AGENT_ENV, &agent.0)
        .env(PREPARING_ENV, token)
        .args(["new-session", "-d", "-s", &session(agent), "-c"])
        .arg(&pane_args[0])
        .args([
            "-e",
            &format!("{AGENT_ENV}={agent}"),
            "-e",
            &format!("{OWNER_ENV}={token}"),
        ])
        .arg(&pane_args[1])
        .arg(ENTRYPOINT)
        .arg(&pane_args[0]);
    let timeout = if scoped {
        SYSTEMD_TIMEOUT
    } else {
        TMUX_TIMEOUT
    };
    checked_detached(&mut cmd, timeout)?;
    let target = format!("={}:", session(agent));
    let result = checked(
        command(dir).args(["display-message", "-p", "-t", &target, "#{session_id}"]),
        TMUX_TIMEOUT,
    )?;
    let session_id = String::from_utf8_lossy(&result.stdout).trim().to_owned();
    if !session_id
        .strip_prefix('$')
        .is_some_and(|n| n.parse::<u32>().is_ok())
    {
        return Err(other("tmux did not return a session ID"));
    }
    Ok(session_id)
}

fn scope_argument(argument: &OsStr) -> OsString {
    // systemd-run expands command arguments. Double literal dollar signs,
    // including on releases before --expand-environment was introduced.
    let mut escaped = Vec::new();
    for byte in argument.as_bytes() {
        escaped.push(*byte);
        if *byte == b'$' {
            escaped.push(*byte);
        }
    }
    OsString::from_vec(escaped)
}

#[derive(Debug)]
pub(crate) struct Pane {
    pub(crate) session: String,
    pub(crate) name: String,
    pub(crate) pane_pid: u32,
    pub(crate) server_pid: u32,
    pub(crate) pane_id: String,
    pub(crate) agent: String,
    pub(crate) token: String,
}

pub(crate) fn pane(dir: &Path, session: &str) -> Result<Pane, PlatformError> {
    let format = "#{session_id}\t#{session_name}\t#{pane_pid}\t#{pid}\t#{pane_id}\t#{pane_dead}";
    let mut cmd = command(dir);
    cmd.args(["list-panes", "-s", "-t", session, "-F", format]);
    let output = checked(&mut cmd, TMUX_TIMEOUT)?;
    let fields: Vec<_> = String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .split('\t')
        .map(str::to_owned)
        .collect();
    let [session_id, name, pid, server, pane_id, dead] = fields.as_slice() else {
        return Err(other("expected a single tmux pane"));
    };
    let parse_pid = |pid: &str| {
        pid.parse::<u32>()
            .ok()
            .filter(|pid| *pid > 1)
            .ok_or_else(|| other("invalid tmux PID"))
    };
    if session_id != session || dead != "0" || !pane_id.starts_with('%') {
        return Err(other("tmux pane identity mismatch"));
    }
    let value = |key: &str| -> Result<String, PlatformError> {
        let mut cmd = command(dir);
        cmd.args(["show-environment", "-t", session, key]);
        let output = checked(&mut cmd, TMUX_TIMEOUT)?;
        let text = String::from_utf8_lossy(&output.stdout);
        text.trim_end()
            .strip_prefix(&format!("{key}="))
            .map(str::to_owned)
            .ok_or_else(|| other("tmux session environment mismatch"))
    };
    Ok(Pane {
        session: session_id.clone(),
        name: name.clone(),
        pane_pid: parse_pid(pid)?,
        server_pid: parse_pid(server)?,
        pane_id: pane_id.clone(),
        agent: value(AGENT_ENV)?,
        token: value(OWNER_ENV)?,
    })
}

pub(crate) fn kill_new_server(dir: &Path) {
    // Used only for a private slot newly created by this launch attempt.
    let _ = checked(command(dir).arg("kill-server"), TMUX_TIMEOUT);
}

pub(crate) fn configure_session(dir: &Path, session: &str) -> Result<(), PlatformError> {
    checked(
        command(dir).args(["set-option", "-t", session, "status", "off"]),
        TMUX_TIMEOUT,
    )?;
    Ok(())
}

pub(crate) fn retain_failed_pane(dir: &Path, session: &str) -> Result<(), PlatformError> {
    // The server lives outside the OOM group. Keep it in the scope until the
    // daemon can snapshot the counters, even if the daemon is restarted.
    checked(
        command(dir).args([
            "set-option",
            "-w",
            "-t",
            &format!("{session}:"),
            "remain-on-exit",
            "failed",
        ]),
        TMUX_TIMEOUT,
    )?;
    Ok(())
}

pub(crate) fn set_path(dir: &Path, session: &str, path: &Path) -> Result<(), PlatformError> {
    checked(
        command(dir)
            .args(["set-environment", "-t", session, "PATH"])
            .arg(path),
        TMUX_TIMEOUT,
    )?;
    Ok(())
}

pub(crate) fn clear_dead_socket(dir: &Path) -> Result<bool, PlatformError> {
    let path = socket(dir);
    match fs::symlink_metadata(&path) {
        Ok(metadata) if !metadata.file_type().is_socket() => {
            return Err(other(format!("expected tmux socket at {}", path.display())));
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(err) => return Err(io_error(&path, err)),
    }
    match UnixStream::connect(&path) {
        Ok(_) => Ok(false),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => {
            fs::remove_file(&path).map_err(|e| io_error(&path, e))?;
            Ok(true)
        }
        Err(err) => Err(io_error(&path, err)),
    }
}

pub(crate) fn capture(dir: &Path, pane_id: &str, lines: usize) -> Result<Output, PlatformError> {
    checked(
        command(dir).args([
            "capture-pane",
            "-p",
            "-t",
            pane_id,
            "-S",
            &format!("-{lines}"),
        ]),
        TMUX_TIMEOUT,
    )
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Launch {
    pub(crate) pid: u32,
    pub(crate) ticks: u64,
    pub(crate) group: String,
    pub(crate) workload: Option<(PathBuf, u64)>,
    /// The cgroup that carries memory.max (parent of the agent branch).
    #[serde(default)]
    pub(crate) limit_group: Option<(PathBuf, u64)>,
    pub(crate) worktree: PathBuf,
    pub(crate) argv: Vec<String>,
    pub(crate) path: PathBuf,
    pub(crate) session_bus: Option<String>,
    /// Slot/launch generation copied into the supervisor status file.
    #[serde(default)]
    pub(crate) generation: u64,
    /// Boot id recorded at prepare time, copied into the status file.
    #[serde(default)]
    pub(crate) boot_id: String,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ExitMemory {
    pub(crate) events: String,
    pub(crate) max: String,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Started {
    pub(crate) pid: u32,
    pub(crate) ticks: Option<u64>,
}

/// Handle private pane re-exec before normal application argument handling.
///
/// Callers linking the Linux backend should return this result from their
/// binary main when present. The pane stays a subreaper for its whole lifetime.
pub fn pane_entrypoint() -> Option<Result<(), PlatformError>> {
    let mut args = env::args_os().skip(1);
    let first = args.next()?;
    if first.as_os_str() == OsStr::new(SPAWN_ENTRYPOINT) {
        let run = (|| {
            let dir = args
                .next()
                .map(PathBuf::from)
                .ok_or_else(|| other("missing spawn supervisor directory"))?;
            if args.next().is_some() {
                return Err(other("unexpected spawn supervisor arguments"));
            }
            crate::spawn::run(&dir)
        })();
        if let Err(err) = &run {
            if let Some(dir) = env::args_os().nth(2).map(PathBuf::from) {
                let _ = crate::atomic_write(&dir.join(BOOTSTRAP_ERROR), err.to_string().as_bytes());
            }
        }
        return Some(run);
    }
    if first.as_os_str() != OsStr::new(ENTRYPOINT) {
        return None;
    }
    let run = (|| {
        let dir = args
            .next()
            .map(PathBuf::from)
            .ok_or_else(|| other("missing pane runtime directory"))?;
        if args.next().is_some() {
            return Err(other("unexpected pane arguments"));
        }
        let dir = crate::private_dir(&dir, false)?;
        let result = supervise(&dir);
        if let Err(err) = &result {
            let _ = crate::atomic_write(&dir.join(BOOTSTRAP_ERROR), err.to_string().as_bytes());
        }
        result
    })();
    Some(run)
}

extern "C" fn keep_reaping(_: libc::c_int) {}

fn supervise(dir: &Path) -> Result<(), PlatformError> {
    let child = start_workload(dir).inspect_err(|_| {
        // Only this path can attest that no workload was spawned.
        let _ = crate::atomic_write(&dir.join(SPAWN_FAILED), b"");
    })?;
    let child_pid = child.id();
    let child_ticks = procfs::process(child_pid)
        .ok()
        .flatten()
        .map(|p| p.start_ticks);
    let publish = procfs::process(child_pid).and_then(|process| {
        crate::write_json(
            &dir.join(STARTED),
            &Started {
                pid: child_pid,
                ticks: process.map(|p| p.start_ticks),
            },
        )
    });
    // Reap the direct workload as well as descendants reparented to the pane.
    // Even a failed publication must keep this anchor alive while children run.
    let status = reap(dir, child_pid)?;
    publish?;
    let launch: Option<Launch> = crate::read_json(&dir.join(GO)).ok();
    // Best effort and before EXITED: the daemon reads EXITED first. The
    // status file is extra evidence for recovery after a daemon restart;
    // a failure here leaves the v0.1 EXITED path untouched.
    if let Some(launch_ref) = &launch {
        let boot_id = if launch_ref.boot_id.is_empty() {
            crate::ownership::boot_id().unwrap_or_default()
        } else {
            launch_ref.boot_id.clone()
        };
        let record = crate::supervise::from_wait_status(
            launch_ref.generation,
            boot_id,
            launch_ref.pid,
            launch_ref.ticks,
            child_pid,
            child_ticks,
            status,
            crate::supervise::now_epoch_secs(),
        );
        if let Err(err) = crate::supervise::write_status(dir, &record) {
            eprintln!("vivarium: cannot write supervisor status: {err}");
        }
    }
    // Best effort and before EXITED: the daemon reads EXITED first.
    if let Some(Launch {
        limit_group: Some((group, inode)),
        ..
    }) = &launch
    {
        let _ = record_exit_memory(dir, group, *inode);
    }
    crate::atomic_write(&dir.join(EXITED), status.to_string().as_bytes())?;
    Ok(())
}

pub(crate) fn record_exit_memory(
    dir: &Path,
    group: &Path,
    inode: u64,
) -> Result<(), PlatformError> {
    // Keep the directory fd open while reading through its /proc path.
    let group = cgroup::Dir::open(group, inode)?;
    let path = group.path();
    crate::write_json(
        &dir.join(EXIT_MEMORY),
        &ExitMemory {
            events: cgroup::read(&path.join("memory.events"))?,
            max: cgroup::read(&path.join("memory.max"))?,
        },
    )
}

fn start_workload(dir: &Path) -> Result<Child, PlatformError> {
    let started = Instant::now();
    let launch = loop {
        match crate::read_json::<Launch>(&dir.join(GO)) {
            Ok(launch) => break launch,
            Err(PlatformError::Io { source, .. })
                if source.kind() == io::ErrorKind::NotFound
                    && started.elapsed() < Duration::from_secs(30) =>
            {
                std::thread::sleep(Duration::from_millis(10))
            }
            Err(err) => return Err(err),
        }
    };
    let pid = std::process::id();
    let evidence = procfs::evidence(pid)?.ok_or_else(|| other("missing pane identity"))?;
    if pid != launch.pid
        || evidence.process.start_ticks != launch.ticks
        || evidence.cgroup.as_deref().unwrap_or("") != launch.group
    {
        return Err(other("pane changed before workload execution"));
    }
    install_reaper(dir)?;
    let (program, args) = launch
        .argv
        .split_first()
        .ok_or_else(|| other("empty workload command"))?;
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(&launch.worktree)
        .env("PATH", launch.path)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    if let Some(address) = launch.session_bus {
        command.env("DBUS_SESSION_BUS_ADDRESS", address);
    } else {
        command.env_remove("DBUS_SESSION_BUS_ADDRESS");
    }
    let join_file = match &launch.workload {
        Some((group, inode)) => {
            let group = cgroup::Dir::open(group, *inode)?;
            let path = group.path().join(cgroup::MAIN).join("cgroup.procs");
            Some(
                OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .map_err(|e| io_error(&path, e))?,
            )
        }
        None => None,
    };
    // SAFETY: both operations are async-signal-safe; the pre-opened cgroup
    // fd is kept alive by the closure until exec or command drop. Signal
    // reset runs before exec so the workload never inherits a SIG_IGN
    // disposition (notably SIGPIPE, which the Rust runtime ignores).
    unsafe {
        command.pre_exec(move || {
            reset_ignored_signals()?;
            match &join_file {
                Some(file) => join_main(file),
                None => Ok(()),
            }
        });
    }
    command.spawn().map_err(|e| io_error(Path::new(program), e))
}

/// Reset every inherited SIG_IGN disposition (at least SIGPIPE, which the
/// Rust runtime ignores in the supervisor) to the default before exec
/// (ARCH §2.4, found by SP-1). Async-signal-safe: `sigaction` queries and
/// sets only. Installed handlers are left alone (they reset on exec).
pub fn reset_ignored_signals() -> io::Result<()> {
    for signal in 1..=31 {
        if signal == libc::SIGKILL || signal == libc::SIGSTOP {
            continue;
        }
        // SAFETY: old_action is a writable sigaction; new_action is null
        // for the query.
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(signal, std::ptr::null(), &mut old) != 0 {
                return Err(io::Error::last_os_error());
            }
            if old.sa_sigaction == libc::SIG_IGN {
                let mut default: libc::sigaction = std::mem::zeroed();
                default.sa_sigaction = libc::SIG_DFL;
                libc::sigemptyset(&mut default.sa_mask);
                if libc::sigaction(signal, &default, std::ptr::null_mut()) != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
        }
    }
    Ok(())
}

fn install_reaper(dir: &Path) -> Result<(), PlatformError> {
    // SAFETY: the prctl option only changes the calling process. The handler
    // takes one integer and performs no operations in the signal context.
    unsafe {
        if libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) != 0 {
            return Err(io_error(dir, io::Error::last_os_error()));
        }
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = keep_reaping as *const () as usize;
        libc::sigemptyset(&mut action.sa_mask);
        for signal in [libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGTERM] {
            if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                return Err(io_error(dir, io::Error::last_os_error()));
            }
        }
    }
    Ok(())
}

fn join_main(file: &File) -> io::Result<()> {
    // SAFETY: the fd is owned by file and points to cgroup.procs.
    if unsafe { libc::write(file.as_raw_fd(), b"0".as_ptr().cast(), 1) } == 1 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(crate) fn reap(dir: &Path, main_pid: u32) -> Result<i32, PlatformError> {
    let mut main_status = None;
    loop {
        let mut status = 0;
        // SAFETY: status is a valid writable integer and the pane owns its children.
        let pid = unsafe { libc::waitpid(-1, &mut status, 0) };
        if pid > 0 {
            if pid as u32 == main_pid {
                main_status = Some(status);
            }
            continue;
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::ECHILD) => {
                return main_status.ok_or_else(|| other("missing workload exit status"))
            }
            _ => return Err(io_error(dir, error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;

    /// /proc/self/status SigIgn mask of a child spawned the supervisor's
    /// way, with or without the pre-exec SIG_IGN reset.
    fn child_sigign_mask(reset: bool) -> u64 {
        let mut command = Command::new("sh");
        command.args(["-c", "grep '^SigIgn:' /proc/self/status"]);
        if reset {
            // SAFETY: reset_ignored_signals only calls async-signal-safe
            // sigaction in the child between fork and exec.
            unsafe {
                command.pre_exec(reset_ignored_signals);
            }
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        let hex = text.strip_prefix("SigIgn:").expect("SigIgn line").trim();
        u64::from_str_radix(hex, 16).unwrap()
    }

    #[test]
    fn child_launched_the_supervisor_way_sees_sigpipe_default() {
        // `Command::spawn` itself resets SIGPIPE in its child, so use
        // SIGUSR1 (signal 10 -> bit 9), which nothing resets, to prove the
        // supervisor's generic SIG_IGN reset: ignore it in this process,
        // spawn the control child (inherits the ignore) and the
        // supervisor-way child (pre-exec reset to default), then restore.
        let signal = libc::SIGUSR1;
        // SAFETY: plain sigaction query/set on one signal in this process.
        unsafe {
            let mut old: libc::sigaction = std::mem::zeroed();
            assert_eq!(libc::sigaction(signal, std::ptr::null(), &mut old), 0);
            let mut ignore: libc::sigaction = std::mem::zeroed();
            ignore.sa_sigaction = libc::SIG_IGN;
            libc::sigemptyset(&mut ignore.sa_mask);
            assert_eq!(libc::sigaction(signal, &ignore, std::ptr::null_mut()), 0);
            let inherited = child_sigign_mask(false);
            let reset = child_sigign_mask(true);
            assert_eq!(libc::sigaction(signal, &old, std::ptr::null_mut()), 0);
            assert_ne!(
                inherited & (1u64 << (signal - 1)),
                0,
                "control child should inherit ignored SIGUSR1, mask={inherited:#x}"
            );
            assert_eq!(
                reset & (1u64 << (signal - 1)),
                0,
                "supervisor child must not inherit ignored SIGUSR1, mask={reset:#x}"
            );
            assert_eq!(
                reset & (1u64 << (libc::SIGPIPE - 1)),
                0,
                "supervisor child must see SIGPIPE default, mask={reset:#x}"
            );
        }
    }
}
