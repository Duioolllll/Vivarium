//! DaemonSpawn supervisor (`vivarium --vivarium-supervise <dir>`, ARCH
//! §2.4, D46): the v0.1 pane supervisor's sibling for fd-passed stdio
//! and daemon-opened PTYs. It announces ready, waits for the daemon's
//! GO (admission + scope placement complete, R-3), then spawns the
//! workload with inherited stdio, bytes argv/env, SIG_IGN reset, and
//! exit-status file delivery (R-6 after a daemon restart).
//!
//! Slot-dir protocol (all files written atomically, daemon reads):
//! `spawn-spec.json` (daemon before spawn) -> `ready.json` (supervisor)
//! -> `go.json` (daemon) -> `started.json` (workload pid/ticks) ->
//! `supervisor-status.json` + `exited` (workload wait status).
//! PTY mode: the master fd arrives as fd 3; the supervisor re-offers
//! it on `master.sock` so a restarted daemon can re-acquire it (R-6).

use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};
use vivarium_core::PlatformError;

use crate::{io_error, other, procfs};

pub const SPEC_FILE: &str = "spawn-spec.json";
pub const READY_FILE: &str = "ready.json";
pub const GO_FILE: &str = "go.json";
pub const MASTER_SOCK: &str = "master.sock";
const GO_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpawnSpec {
    pub generation: u64,
    pub boot_id: String,
    /// Workload argv hex-encoded per element (bytes-safe, ARCH §2.4).
    pub argv_hex: Vec<String>,
    pub cwd: String,
    /// `(key, value)` env overrides, both hex-encoded.
    pub env_hex: Vec<(String, String)>,
    /// `"stdio"` or `"pty"`.
    pub mode: String,
    pub rows: u16,
    pub cols: u16,
    pub owner_nonce: String,
    pub agent_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ready {
    pub pid: u32,
    pub ticks: u64,
    pub cgroup: String,
    pub boot_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Go {
    pub generation: u64,
    pub boot_id: String,
    pub supervisor_pid: u32,
    pub supervisor_ticks: u64,
}

fn hex_decode(text: &str) -> Result<Vec<u8>, PlatformError> {
    if text.len() % 2 != 0 {
        return Err(other("odd-length hex in spawn spec"));
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(text.len() / 2);
    for pair in bytes.chunks(2) {
        let hi = char::from(pair[0])
            .to_digit(16)
            .ok_or_else(|| other("bad hex in spawn spec"))?;
        let lo = char::from(pair[1])
            .to_digit(16)
            .ok_or_else(|| other("bad hex in spawn spec"))?;
        out.push(((hi << 4) | lo) as u8);
    }
    Ok(out)
}

/// Open a fresh pty pair (master, slave) for DaemonSpawn PTY mode.
pub fn openpty() -> Result<(File, File), PlatformError> {
    let mut master: RawFd = -1;
    let mut slave: RawFd = -1;
    // SAFETY: out-params point to writable fds; null termios/winsize.
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if rc != 0 {
        return Err(io_error(Path::new("openpty"), io::Error::last_os_error()));
    }
    // SAFETY: openpty handed us ownership of both descriptors.
    Ok(unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) })
}

/// Current terminal size (rows, cols) of an fd, zeros when unavailable.
pub fn window_size(fd: RawFd) -> (u16, u16) {
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: size is a writable winsize for the query ioctl.
    if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) } != 0 {
        return (0, 0);
    }
    (size.ws_row, size.ws_col)
}

/// Set the terminal size of an fd (master side) — the client's
/// SIGWINCH relay ends here (TIOCSWINSZ).
pub fn set_window_size(fd: RawFd, rows: u16, cols: u16) -> io::Result<()> {
    let size = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: size is a readable winsize for the set ioctl.
    if unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &size) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Record the workload pid the forwarding handler should signal.
fn set_workload_pid(pid: u32) {
    WORKLOAD_PID.store(pid as i32, Ordering::Relaxed);
}

static WORKLOAD_PID: AtomicI32 = AtomicI32::new(0);

extern "C" fn forward_to_workload(signal: libc::c_int) {
    let pid = WORKLOAD_PID.load(Ordering::Relaxed);
    if pid > 0 {
        // SAFETY: kill is async-signal-safe; pid is our recorded child.
        unsafe { libc::kill(pid as libc::pid_t, signal) };
    }
}

extern "C" fn hangup_workload(_signal: libc::c_int) {
    // Daemon hangup (pty hold expiry): drop our master copy (fd 3)
    // so the slave sees EOF/HUP, then SIGHUP the workload.
    // SAFETY: close/kill are async-signal-safe.
    unsafe {
        libc::close(3);
        let pid = WORKLOAD_PID.load(Ordering::Relaxed);
        if pid > 0 {
            libc::kill(pid as libc::pid_t, libc::SIGHUP);
        }
    }
}

fn install_supervisor_signals(pty: bool) -> Result<(), PlatformError> {
    // SAFETY: prctl/sigaction only affect this process; the handler
    // performs a single kill(2) and no allocation.
    unsafe {
        if libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) != 0 {
            return Err(io_error(
                Path::new("spawn supervisor"),
                io::Error::last_os_error(),
            ));
        }
        let mut forward: libc::sigaction = std::mem::zeroed();
        forward.sa_sigaction = forward_to_workload as *const () as usize;
        libc::sigemptyset(&mut forward.sa_mask);
        let mut ignore: libc::sigaction = std::mem::zeroed();
        ignore.sa_sigaction = libc::SIG_IGN;
        libc::sigemptyset(&mut ignore.sa_mask);
        // Job-control signals the supervisor must never act on while
        // sharing the workload's PTY (SP-4): the tty delivers them to
        // the foreground group (the workload) instead.
        let ignored: &[libc::c_int] = if pty {
            &[
                libc::SIGINT,
                libc::SIGQUIT,
                libc::SIGTSTP,
                libc::SIGTTIN,
                libc::SIGTTOU,
            ]
        } else {
            &[]
        };
        for signal in ignored {
            if libc::sigaction(*signal, &ignore, std::ptr::null_mut()) != 0 {
                return Err(io_error(
                    Path::new("spawn supervisor"),
                    io::Error::last_os_error(),
                ));
            }
        }
        for signal in [libc::SIGHUP, libc::SIGTERM, libc::SIGUSR1] {
            if libc::sigaction(signal, &forward, std::ptr::null_mut()) != 0 {
                return Err(io_error(
                    Path::new("spawn supervisor"),
                    io::Error::last_os_error(),
                ));
            }
        }
        if pty {
            let mut hangup: libc::sigaction = std::mem::zeroed();
            hangup.sa_sigaction = hangup_workload as *const () as usize;
            libc::sigemptyset(&mut hangup.sa_mask);
            if libc::sigaction(libc::SIGUSR2, &hangup, std::ptr::null_mut()) != 0 {
                return Err(io_error(
                    Path::new("spawn supervisor"),
                    io::Error::last_os_error(),
                ));
            }
        }
        if !pty {
            for signal in [libc::SIGINT, libc::SIGQUIT, libc::SIGUSR2] {
                if libc::sigaction(signal, &forward, std::ptr::null_mut()) != 0 {
                    return Err(io_error(
                        Path::new("spawn supervisor"),
                        io::Error::last_os_error(),
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Child-side PTY setup between fork and exec (async-signal-safe
/// calls only): new session, controlling terminal, foreground group.
fn become_ctty_owner(rows: u16, cols: u16) -> io::Result<()> {
    // SAFETY: setsid/ioctl/sigprocmask/tcsetpgrp are async-signal-safe.
    unsafe {
        if libc::setsid() == -1 {
            return Err(io::Error::last_os_error());
        }
        if libc::ioctl(0, libc::TIOCSCTTY, 0) == -1 {
            return Err(io::Error::last_os_error());
        }
        // Ignore SIGTTOU around tcsetpgrp (SP-4): block it with the
        // signal mask (restored after) rather than a disposition,
        // which would survive exec into the workload.
        let mut mask: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut mask);
        libc::sigaddset(&mut mask, libc::SIGTTOU);
        let mut previous: libc::sigset_t = std::mem::zeroed();
        libc::sigprocmask(libc::SIG_BLOCK, &mask, &mut previous);
        let rc = libc::tcsetpgrp(0, libc::getpgrp());
        libc::sigprocmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut());
        if rc == -1 {
            return Err(io::Error::last_os_error());
        }
        if rows > 0 || cols > 0 {
            let size = libc::winsize {
                ws_row: rows,
                ws_col: cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            libc::ioctl(0, libc::TIOCSWINSZ, &size);
        }
    }
    Ok(())
}

/// Supervisor main for `--vivarium-supervise <dir>`; Ok(()) after the
/// workload's status file is written (the workload status lives in
/// the file, not in this process's exit code).
/// Close every inherited fd except stdio (and the PTY master on
/// fd 3 in pty mode): a supervisor that inherits a pipe's write end
/// would keep the workload's stdin open forever (no EOF).
fn close_extra_fds(keep_master: bool) {
    for fd in 3..1024 {
        if keep_master && fd == 3 {
            continue;
        }
        // SAFETY: close on a possibly-closed fd just errors (ignored).
        unsafe { libc::close(fd) };
    }
}

pub fn run(dir: &Path) -> Result<(), PlatformError> {
    let dir = crate::private_dir(dir, false)?;
    let spec: SpawnSpec = crate::read_json(&dir.join(SPEC_FILE))?;
    close_extra_fds(spec.mode == "pty");
    let pid = std::process::id();
    let evidence =
        procfs::evidence(pid)?.ok_or_else(|| other("missing spawn supervisor identity"))?;
    let ready = Ready {
        pid,
        ticks: evidence.process.start_ticks,
        cgroup: evidence.cgroup.clone().unwrap_or_default(),
        boot_id: crate::ownership::boot_id()?,
    };
    crate::write_json(&dir.join(READY_FILE), &ready)?;

    let pty = spec.mode == "pty";
    if pty {
        start_master_server(&dir);
    }

    let go = wait_go(&dir)?;
    if go.generation != spec.generation
        || go.boot_id != ready.boot_id
        || go.supervisor_pid != pid
        || go.supervisor_ticks != ready.ticks
    {
        return Err(other("spawn GO identity mismatch"));
    }

    install_supervisor_signals(pty)?;

    let mut argv = Vec::with_capacity(spec.argv_hex.len());
    for item in &spec.argv_hex {
        argv.push(OsString::from_vec(hex_decode(item)?));
    }
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| other("empty workload command"))?;
    let rows = spec.rows;
    let cols = spec.cols;
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(&spec.cwd)
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit());
    command.env_clear();
    let mut has_path = false;
    for (key, value) in &spec.env_hex {
        let key = OsString::from_vec(hex_decode(key)?);
        has_path |= key == "PATH";
        command.env(&key, OsString::from_vec(hex_decode(value)?));
    }
    if !has_path {
        command.env(
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        );
    }
    command.env("VIVARIUM_OWNER_NONCE", &spec.owner_nonce);
    command.env("VIVARIUM_AGENT_ID", &spec.agent_id);
    // SAFETY: the closure runs in the forked child before exec and
    // calls only async-signal-safe operations (sigaction queries in
    // reset_ignored_signals, setsid/ioctl/tcsetpgrp for PTY mode).
    unsafe {
        if pty {
            command.pre_exec(move || {
                crate::tmux::reset_ignored_signals()?;
                become_ctty_owner(rows, cols)
            });
        } else {
            command.pre_exec(crate::tmux::reset_ignored_signals);
        }
    }
    let child = command
        .spawn()
        .map_err(|e| io_error(Path::new(program), e))?;
    let child_pid = child.id();
    set_workload_pid(child_pid);
    let child_ticks = procfs::process(child_pid)
        .ok()
        .flatten()
        .map(|p| p.start_ticks);
    let _ = crate::write_json(
        &dir.join(crate::tmux::STARTED),
        &crate::tmux::Started {
            pid: child_pid,
            ticks: child_ticks,
        },
    );

    let status = crate::tmux::reap(&dir, child_pid)?;
    let record = crate::supervise::from_wait_status(
        spec.generation,
        ready.boot_id.clone(),
        pid,
        ready.ticks,
        child_pid,
        child_ticks,
        status,
        crate::supervise::now_epoch_secs(),
    );
    if let Err(err) = crate::supervise::write_status(&dir, &record) {
        let _ = crate::atomic_write(
            &dir.join(crate::tmux::BOOTSTRAP_ERROR),
            format!("cannot write supervisor status: {err}").as_bytes(),
        );
    }
    crate::atomic_write(
        &dir.join(crate::tmux::EXITED),
        status.to_string().as_bytes(),
    )?;
    Ok(())
}

fn wait_go(dir: &Path) -> Result<Go, PlatformError> {
    let started = Instant::now();
    loop {
        match crate::read_json::<Go>(&dir.join(GO_FILE)) {
            Ok(go) => return Ok(go),
            Err(PlatformError::Io { source, .. })
                if source.kind() == io::ErrorKind::NotFound && started.elapsed() < GO_TIMEOUT =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => return Err(err),
        }
    }
}

/// Re-offer the inherited PTY master (fd 3) on `master.sock` so a
/// restarted daemon can re-acquire it for `worker.attach_client`.
fn start_master_server(dir: &Path) {
    let path = dir.join(MASTER_SOCK);
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(_) => return,
    };
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            // SAFETY: fd 3 was dup2'ed open by the daemon for the
            // supervisor child; sending it with SCM_RIGHTS is safe.
            let sent = crate::send_rights(stream.as_raw_fd(), &[3], b"M");
            let _ = sent;
        }
    });
}

/// Path of the slot dir for one agent's spawn worker.
pub fn slot_dir(runtime: &Path, agent: &str) -> PathBuf {
    runtime.join("spawn").join(agent)
}
