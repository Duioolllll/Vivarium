//! `vivarium run --mode stdio|pty` (ARCH §2.4/§2.5, R-4/R-5/R-6):
//! DaemonSpawn client. Stdio passes the caller's fds to the daemon
//! by SCM_RIGHTS once; PTY relays bytes over the returned master
//! fd and maps SIGWINCH -> TIOCSWINSZ — the daemon is never on the
//! byte path. Client signals forward via `worker.signal`; socket
//! loss (daemon restart) reconnects and re-attaches with the lease,
//! then keeps waiting for the exit status.

use std::ffi::OsString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{json, Value};
use vivarium_core::runtime_model::{
    CLI_DAEMON_UNAVAILABLE_EXIT_CODE, CLI_REFUSAL_EXIT_CODE, RpcErrorCode,
};
use vivarium_daemon::{Client, Paths, RpcError};

fn random_hex(bytes: usize) -> Result<String> {
    // Shared entropy/formatting with vivarium-sys; this call site's
    // error text ("cannot generate random bytes") is unchanged.
    vivarium_sys::random_hex_bytes(bytes)
        .map_err(|_| anyhow::anyhow!("cannot generate random bytes"))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn dup_owned(fd: i32) -> Result<OwnedFd> {
    // SAFETY: dup of our own stdio descriptor.
    let dup = unsafe { libc::dup(fd) };
    if dup == -1 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: dup returned a fresh owned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(dup) })
}

static SIGNAL_PIPE_W: AtomicI32 = AtomicI32::new(-1);

extern "C" fn forward_signal(signal: libc::c_int) {
    let fd = SIGNAL_PIPE_W.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = signal as u8;
        // SAFETY: write is async-signal-safe; one byte.
        unsafe {
            libc::write(fd, &byte as *const u8 as *const libc::c_void, 1);
        }
    }
}

struct SignalPipe {
    read: OwnedFd,
    _write: OwnedFd,
}

impl SignalPipe {
    fn install(signals: &[libc::c_int]) -> Result<Self> {
        let mut fds = [0; 2];
        // SAFETY: pipe2 with CLOEXEC on both ends.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        // SAFETY: fresh owned descriptors from pipe2.
        let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        SIGNAL_PIPE_W.store(write.as_raw_fd(), Ordering::Relaxed);
        // SAFETY: sigaction only; the handler performs one write(2).
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = forward_signal as *const () as usize;
            libc::sigemptyset(&mut action.sa_mask);
            for signal in signals {
                if libc::sigaction(*signal, &action, std::ptr::null_mut()) != 0 {
                    return Err(io::Error::last_os_error().into());
                }
            }
        }
        Ok(Self {
            read,
            _write: write,
        })
    }

    fn poll_signals(&self, timeout_ms: i32) -> Vec<i32> {
        let mut pfd = libc::pollfd {
            fd: self.read.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: writable poll descriptor.
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc <= 0 || pfd.revents & libc::POLLIN == 0 {
            return Vec::new();
        }
        let mut buf = [0u8; 64];
        // SAFETY: read end of our own pipe.
        let n = unsafe { libc::read(self.read.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n <= 0 {
            return Vec::new();
        }
        buf[..n as usize].iter().map(|b| i32::from(*b)).collect()
    }
}

struct Session {
    paths: Paths,
    client: Option<Client>,
    worker_id: String,
    lease: String,
}

impl Session {
    /// (Re)connect and re-attach; returns a fresh PTY master dup on
    /// pty attach when the daemon offers one.
    fn reconnect(&mut self, pty: bool) -> Option<Vec<OwnedFd>> {
        let mut client = Client::connect(&self.paths.socket).ok()?;
        let params = json!({"worker_id": self.worker_id, "lease": self.lease});
        let fds = if pty {
            match client.call_with_fd_reply("worker.attach_client", params) {
                Ok((_value, fds)) => fds,
                Err(_) => return None,
            }
        } else {
            match client.call::<Value>("worker.attach_client", params) {
                Ok(_) => Vec::new(),
                Err(_) => return None,
            }
        };
        self.client = Some(client);
        Some(fds)
    }

    /// `Ok(None)` means no answer yet (transport failure; the
    /// caller reconnects). A daemon RPC error is definitive for
    /// this worker (e.g. the queued spawn was rejected) and is
    /// propagated instead of being retried forever.
    fn status(&mut self) -> Result<Option<Value>> {
        let Some(client) = self.client.as_mut() else {
            return Ok(None);
        };
        match client.call::<Value>(
            "worker.status",
            json!({"worker_id": self.worker_id, "lease": self.lease}),
        ) {
            Ok(value) => Ok(Some(value)),
            Err(error) => {
                let Some(rpc) = error.downcast_ref::<RpcError>() else {
                    return Ok(None);
                };
                if crate::exec_cmd::is_transient_rpc(rpc) {
                    return Ok(None);
                }
                // Propagate only definitive daemon answers: the
                // capacity refusal (R-D9 terminal status) and
                // terminal-reservation domain errors (-32000). All
                // other RPC errors keep the reconnect behaviour —
                // propagating them would let a transient daemon
                // overload kill a running workload (R-D9b).
                if rpc.code == RpcErrorCode::Capacity.code() || rpc.code == -32000 {
                    return Err(error);
                }
                Ok(None)
            }
        }
    }

    fn signal(&mut self, signal: i32) {
        if let Some(client) = self.client.as_mut() {
            let _ = client.call::<Value>(
                "worker.signal",
                json!({"worker_id": self.worker_id, "lease": self.lease, "signal": signal}),
            );
        }
    }

    /// Poll status, reconnecting across a daemon restart (R-6).
    /// Returns the status value once one is obtained.
    fn status_wait(&mut self, signals: &SignalPipe, pty: bool) -> Result<Value> {
        let mut backoff = Duration::from_millis(200);
        loop {
            if let Some(status) = self.status()? {
                return Ok(status);
            }
            self.client = None;
            loop {
                let _ = signals.poll_signals(0);
                std::thread::sleep(backoff);
                if self.reconnect(pty).is_some() {
                    break;
                }
                backoff = (backoff * 2).min(Duration::from_secs(2));
            }
        }
    }
}

fn exit_with(value: &Value) -> i32 {
    if let Some(signal) = value["signal"].as_i64() {
        let signal = signal as libc::c_int;
        // Die by the workload's signal, exactly like InPlaceExec.
        // SAFETY: reset to default then raise against ourselves.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut());
            libc::kill(libc::getpid(), signal);
        }
        128 + signal as i32
    } else {
        value["exit_code"].as_i64().unwrap_or(1) as i32
    }
}

fn refusal(error: &anyhow::Error) -> Option<i32> {
    let rpc = error.downcast_ref::<RpcError>()?;
    use vivarium_core::runtime_model::RpcErrorCode;
    if !matches!(
        rpc.code,
        code if code == RpcErrorCode::Capacity.code()
            || code == RpcErrorCode::PlacementRefused.code()
            || code == RpcErrorCode::AccountingOverlap.code()
    ) {
        return None;
    }
    match rpc.data.as_ref().and_then(|data| data["code"].as_str()) {
        Some(code) => {
            let detail = rpc
                .message
                .strip_prefix(&format!("{code}: "))
                .unwrap_or(&rpc.message);
            eprintln!("vivarium: refused: {code}: {detail}");
        }
        None => eprintln!("vivarium: refused: {}", rpc.message),
    }
    Some(CLI_REFUSAL_EXIT_CODE)
}

pub fn run(agent: String, mode: &str, command: Vec<OsString>) -> Result<i32> {
    let paths = Paths::from_env()?;
    let pty = mode == "pty";
    let worktree = std::env::current_dir()?;
    let argv_hex: Vec<String> = command
        .iter()
        .map(|arg| hex(arg.as_os_str().as_encoded_bytes()))
        .collect();
    let env_hex: Vec<(String, String)> = std::env::vars_os()
        .map(|(k, v)| {
            (
                hex(k.as_os_str().as_encoded_bytes()),
                hex(v.as_os_str().as_encoded_bytes()),
            )
        })
        .collect();
    let (mut rows, mut cols) = vivarium_sys::spawn::window_size(0);
    if rows == 0 && cols == 0 {
        (rows, cols) = vivarium_sys::spawn::window_size(1);
    }
    if rows == 0 && cols == 0 {
        rows = 24;
        cols = 80;
    }
    let params = json!({
        "agent": agent,
        "worktree": worktree,
        "pid": std::process::id(),
        "argv_hex": argv_hex,
        "io_mode": mode,
        "idempotency_key": random_hex(16)?,
        "rows": if pty { rows } else { 0 },
        "cols": if pty { cols } else { 0 },
        "env_hex": env_hex,
    });
    let mut client = match Client::connect(&paths.socket) {
        Ok(client) => client,
        Err(_) => {
            eprintln!("vivarium: daemon unavailable");
            return Ok(CLI_DAEMON_UNAVAILABLE_EXIT_CODE);
        }
    };
    let (started, master_fds): (Value, Vec<OwnedFd>) = if pty {
        match client.call_with_fd_reply("worker.start", params) {
            Ok(pair) => pair,
            Err(error) => {
                if let Some(code) = refusal(&error) {
                    return Ok(code);
                }
                return Err(error);
            }
        }
    } else {
        let fds = vec![dup_owned(0)?, dup_owned(1)?, dup_owned(2)?];
        match client.call_with_fds::<Value>("worker.start", params, &fds) {
            Ok(value) => (value, Vec::new()),
            Err(error) => {
                if let Some(code) = refusal(&error) {
                    return Ok(code);
                }
                return Err(error);
            }
        }
    };
    let worker_id = started["worker_id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("daemon worker.start reply lacks worker_id"))?
        .to_owned();
    let lease = started["lease_token"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("daemon worker.start reply lacks lease_token"))?
        .to_owned();
    let mut session = Session {
        paths,
        client: Some(client),
        worker_id,
        lease,
    };
    if pty {
        let signals = SignalPipe::install(&[
            libc::SIGINT,
            libc::SIGTERM,
            libc::SIGHUP,
            libc::SIGQUIT,
            libc::SIGWINCH,
        ])?;
        if let Some(master) = master_fds.into_iter().next() {
            run_pty(session, master, signals)
        } else {
            // Queued for admission: wait until spawned, then attach
            // to receive the PTY master. Pace the poll: status_wait
            // returns immediately on success, so without the signal
            // poll below this loop busy-spins on worker.status.
            loop {
                for signal in signals.poll_signals(250) {
                    if signal != libc::SIGWINCH {
                        // No worker-cancel RPC exists, and worker.signal
                        // is invalid for a pending spawn (no ownership
                        // row yet). Dropping the client is the daemon's
                        // existing queued-cancel path: spawn_detached
                        // cancels the admission ticket and terminalizes
                        // the reservation. Exit conventionally 128+sig.
                        session.client = None;
                        return Ok(128 + signal);
                    }
                }
                let status = match session.status_wait(&signals, true) {
                    Ok(status) => status,
                    Err(error) => {
                        if let Some(code) = refusal(&error) {
                            return Ok(code);
                        }
                        return Err(error);
                    }
                };
                if status["state"].as_str() == Some("exited") {
                    return Ok(exit_with(&status));
                }
                if status["state"].as_str() == Some("running") {
                    match session.reconnect(true) {
                        Some(fds) if !fds.is_empty() => {
                            return run_pty(session, fds.into_iter().next().unwrap(), signals);
                        }
                        _ => std::thread::sleep(Duration::from_millis(200)),
                    }
                }
            }
        }
    } else {
        run_stdio(session)
    }
}

fn run_stdio(mut session: Session) -> Result<i32> {
    let signals = SignalPipe::install(&[libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT])?;
    loop {
        for signal in signals.poll_signals(250) {
            session.signal(signal);
        }
        let status = match session.status_wait(&signals, false) {
            Ok(status) => status,
            Err(error) => {
                if let Some(code) = refusal(&error) {
                    return Ok(code);
                }
                return Err(error);
            }
        };
        if status["state"].as_str() == Some("exited") {
            return Ok(exit_with(&status));
        }
    }
}

struct RawGuard {
    saved: Option<libc::termios>,
}

impl RawGuard {
    fn new(fd: i32) -> Self {
        // SAFETY: tcgetattr/tcsetattr on our own terminal fd.
        unsafe {
            let mut term: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut term) != 0 {
                return Self { saved: None };
            }
            let saved = term;
            libc::cfmakeraw(&mut term);
            libc::tcsetattr(fd, libc::TCSANOW, &term);
            Self { saved: Some(saved) }
        }
    }
}

impl Drop for RawGuard {
    fn drop(&mut self) {
        // SAFETY: restoring our own saved termios.
        unsafe {
            if let Some(term) = &self.saved {
                libc::tcsetattr(0, libc::TCSANOW, term);
            }
        }
    }
}

fn run_pty(mut session: Session, master: OwnedFd, signals: SignalPipe) -> Result<i32> {
    let master_fd = master;
    let raw = RawGuard::new(0);
    let mut stdin_eof = false;
    let mut last_status = Instant::now();
    let mut buffer = [0u8; 8192];
    loop {
        let mut fds = [
            libc::pollfd {
                fd: master_fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: if stdin_eof { -1 } else { 0 },
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: signals.read.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: writable poll array of three initialized descriptors.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 3, 200) };
        if rc > 0 {
            if fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                // SAFETY: read from the PTY master we own.
                let n = unsafe {
                    libc::read(
                        master_fd.as_raw_fd(),
                        buffer.as_mut_ptr().cast(),
                        buffer.len(),
                    )
                };
                if n > 0 {
                    // SAFETY: write relayed bytes to our stdout fd.
                    let mut done = 0;
                    while done < n as usize {
                        let written = unsafe {
                            libc::write(1, buffer.as_ptr().add(done).cast(), (n as usize) - done)
                        };
                        if written <= 0 {
                            break;
                        }
                        done += written as usize;
                    }
                } else {
                    break;
                }
            }
            if fds[1].revents & libc::POLLIN != 0 {
                // SAFETY: read from our stdin.
                let n = unsafe { libc::read(0, buffer.as_mut_ptr().cast(), buffer.len()) };
                if n > 0 {
                    // SAFETY: write relayed bytes to the PTY master.
                    let mut done = 0;
                    while done < n as usize {
                        let written = unsafe {
                            libc::write(
                                master_fd.as_raw_fd(),
                                buffer.as_ptr().add(done).cast(),
                                (n as usize) - done,
                            )
                        };
                        if written <= 0 {
                            break;
                        }
                        done += written as usize;
                    }
                } else {
                    stdin_eof = true;
                }
            }
            if fds[2].revents & libc::POLLIN != 0 {
                for signal in signals.poll_signals(0) {
                    if signal == libc::SIGWINCH {
                        let mut size = vivarium_sys::spawn::window_size(0);
                        if size == (0, 0) {
                            size = vivarium_sys::spawn::window_size(1);
                        }
                        let _ = vivarium_sys::spawn::set_window_size(
                            master_fd.as_raw_fd(),
                            size.0,
                            size.1,
                        );
                    } else {
                        session.signal(signal);
                    }
                }
            }
        }
        if last_status.elapsed() >= Duration::from_secs(1) {
            last_status = Instant::now();
            let status = match session.status_wait(&signals, true) {
                Ok(status) => status,
                Err(error) => {
                    if let Some(code) = refusal(&error) {
                        return Ok(code);
                    }
                    return Err(error);
                }
            };
            if status["state"].as_str() == Some("exited") {
                drop(raw);
                return Ok(exit_with(&status));
            }
        }
    }
    drop(raw);
    // Master EOF: the workload is exiting (or hung up). Deliver its
    // status, reconnecting across a daemon restart if needed. A
    // re-attach may offer a fresh master dup; it is closed unused.
    loop {
        let status = match session.status_wait(&signals, true) {
            Ok(status) => status,
            Err(error) => {
                if let Some(code) = refusal(&error) {
                    return Ok(code);
                }
                return Err(error);
            }
        };
        if status["state"].as_str() == Some("exited") {
            return Ok(exit_with(&status));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}
