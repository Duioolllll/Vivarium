//! `vivarium run --mode stdio|pty` client tests (DaemonSpawn):
//! a fake daemon serves worker.start/status/signal/attach_client
//! over a Unix socket with SCM_RIGHTS and launches the REAL
//! supervisor (`vivarium --vivarium-supervise`) exactly the way the
//! daemon does (ready/GO handshake, inherited stdio or PTY slave
//! + master on fd 3). No systemd/cgroups here; real-cgroup e2e is
//!
//! BLOCKED in this environment (see task report).

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tempfile::{tempdir, TempDir};

const AGENT_ID: &str = "a1b2c3d4e5f6";

fn boot_id() -> String {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .unwrap()
        .trim()
        .to_owned()
}

struct FakeWorker {
    lease: String,
    slot: PathBuf,
    supervisor: Child,
    master: Option<File>,
    io_mode: String,
}

struct FakeDaemon {
    socket: PathBuf,
    workers: Arc<Mutex<HashMap<String, FakeWorker>>>,
    counter: Arc<Mutex<u64>>,
    stop: Arc<AtomicBool>,
    queue_hold: Arc<AtomicBool>,
    status_refuse: Arc<AtomicBool>,
    status_errors: Arc<Mutex<VecDeque<(i64, String)>>>,
    status_calls: Arc<AtomicUsize>,
    handle: Option<thread::JoinHandle<()>>,
}

impl FakeDaemon {
    fn start(runtime: &Path) -> Self {
        let socket = runtime.join("vivarium.sock");
        let workers = Arc::new(Mutex::new(HashMap::new()));
        let counter = Arc::new(Mutex::new(0u64));
        let stop = Arc::new(AtomicBool::new(false));
        let queue_hold = Arc::new(AtomicBool::new(false));
        let status_refuse = Arc::new(AtomicBool::new(false));
        let status_errors = Arc::new(Mutex::new(VecDeque::new()));
        let status_calls = Arc::new(AtomicUsize::new(0));
        let handle = Self::listen(
            runtime.to_path_buf(),
            socket.clone(),
            workers.clone(),
            counter.clone(),
            stop.clone(),
            queue_hold.clone(),
            status_refuse.clone(),
            status_errors.clone(),
            status_calls.clone(),
        );
        Self {
            socket,
            workers,
            counter,
            stop,
            queue_hold,
            status_refuse,
            status_errors,
            status_calls,
            handle: Some(handle),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn listen(
        runtime: PathBuf,
        socket: PathBuf,
        workers: Arc<Mutex<HashMap<String, FakeWorker>>>,
        counter: Arc<Mutex<u64>>,
        stop: Arc<AtomicBool>,
        queue_hold: Arc<AtomicBool>,
        status_refuse: Arc<AtomicBool>,
        status_errors: Arc<Mutex<VecDeque<(i64, String)>>>,
        status_calls: Arc<AtomicUsize>,
    ) -> thread::JoinHandle<()> {
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let Ok((stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let (
                    workers,
                    counter,
                    runtime,
                    queue_hold,
                    status_refuse,
                    status_errors,
                    status_calls,
                ) = (
                    workers.clone(),
                    counter.clone(),
                    runtime.clone(),
                    queue_hold.clone(),
                    status_refuse.clone(),
                    status_errors.clone(),
                    status_calls.clone(),
                );
                thread::spawn(move || {
                    serve_conn(
                        stream,
                        runtime,
                        workers,
                        counter,
                        queue_hold,
                        status_refuse,
                        status_errors,
                        status_calls,
                    )
                });
            }
        })
    }

    /// Simulated daemon restart: listener dies and rebinds; the
    /// worker registry (and supervisors) survive, like the real one.
    fn restart(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = UnixStream::connect(&self.socket);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.socket);
        self.stop = Arc::new(AtomicBool::new(false));
        self.handle = Some(Self::listen(
            self.socket.parent().unwrap().to_path_buf(),
            self.socket.clone(),
            self.workers.clone(),
            self.counter.clone(),
            self.stop.clone(),
            self.queue_hold.clone(),
            self.status_refuse.clone(),
            self.status_errors.clone(),
            self.status_calls.clone(),
        ));
    }
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = UnixStream::connect(&self.socket);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        for worker in self.workers.lock().unwrap().values_mut() {
            let _ = worker.supervisor.kill();
            let _ = worker.supervisor.wait();
        }
    }
}

struct LineReader {
    buffer: Vec<u8>,
}

impl LineReader {
    fn read_line(&mut self, stream: &UnixStream) -> Option<(Vec<u8>, Vec<OwnedFd>)> {
        loop {
            if let Some(pos) = self.buffer.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.buffer.drain(..=pos).collect();
                return Some((line, Vec::new()));
            }
            let mut chunk = [0u8; 16384];
            let (n, fds) = vivarium_sys::recv_rights(stream.as_raw_fd(), &mut chunk, 8).ok()?;
            if n == 0 {
                return None;
            }
            self.buffer.extend_from_slice(&chunk[..n]);
            // Fds ride the first chunk of a line; attach them now.
            if self.buffer.contains(&b'\n') {
                let line: Vec<u8> = self
                    .buffer
                    .drain(..=self.buffer.iter().position(|b| *b == b'\n').unwrap())
                    .collect();
                return Some((line, fds));
            }
            // Fds without a newline yet are kept aside.
            if !fds.is_empty() {
                // Stash by prepending to a side channel: simplest is
                // to treat the chunk boundary as the line framing for
                // our single-request connections, but keep correctness
                // by returning fds with the completed line below.
                return self.read_line_rest(stream, fds);
            }
        }
    }

    fn read_line_rest(
        &mut self,
        stream: &UnixStream,
        mut carry: Vec<OwnedFd>,
    ) -> Option<(Vec<u8>, Vec<OwnedFd>)> {
        loop {
            if let Some(pos) = self.buffer.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.buffer.drain(..=pos).collect();
                return Some((line, std::mem::take(&mut carry)));
            }
            let mut chunk = [0u8; 16384];
            let (n, fds) = vivarium_sys::recv_rights(stream.as_raw_fd(), &mut chunk, 8).ok()?;
            carry.extend(fds);
            if n == 0 {
                return None;
            }
            self.buffer.extend_from_slice(&chunk[..n]);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn serve_conn(
    stream: UnixStream,
    runtime: PathBuf,
    workers: Arc<Mutex<HashMap<String, FakeWorker>>>,
    counter: Arc<Mutex<u64>>,
    queue_hold: Arc<AtomicBool>,
    status_refuse: Arc<AtomicBool>,
    status_errors: Arc<Mutex<VecDeque<(i64, String)>>>,
    status_calls: Arc<AtomicUsize>,
) {
    let mut reader = LineReader { buffer: Vec::new() };
    let mut writer = match stream.try_clone() {
        Ok(w) => w,
        Err(_) => return,
    };
    while let Some((line, fds)) = reader.read_line(&stream) {
        let Ok(request) = serde_json::from_slice::<Value>(&line) else {
            return;
        };
        let id = request["id"].clone();
        let method = request["method"].as_str().unwrap_or("").to_owned();
        let params = request["params"].clone();
        let (response, reply_fds) = handle(
            &method,
            params,
            fds,
            &runtime,
            &workers,
            &counter,
            &queue_hold,
            &status_refuse,
            &status_errors,
            &status_calls,
        );
        let envelope = match response {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err((code, message)) => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
            }
        };
        let mut bytes = serde_json::to_vec(&envelope).unwrap();
        bytes.push(b'\n');
        if reply_fds.is_empty() {
            if writer.write_all(&bytes).is_err() {
                return;
            }
        } else {
            let rights: Vec<i32> = reply_fds.iter().map(|f| f.as_raw_fd()).collect();
            if vivarium_sys::send_rights(writer.as_raw_fd(), &rights, &bytes).is_err() {
                return;
            }
        }
    }
}

type MethodResult = std::result::Result<Value, (i64, String)>;

#[allow(clippy::too_many_arguments)]
fn handle(
    method: &str,
    params: Value,
    fds: Vec<OwnedFd>,
    runtime: &Path,
    workers: &Arc<Mutex<HashMap<String, FakeWorker>>>,
    counter: &Arc<Mutex<u64>>,
    queue_hold: &AtomicBool,
    status_refuse: &AtomicBool,
    status_errors: &Arc<Mutex<VecDeque<(i64, String)>>>,
    status_calls: &AtomicUsize,
) -> (MethodResult, Vec<OwnedFd>) {
    match method {
        "worker.start" => match start_worker(params, fds, runtime, workers, counter, queue_hold) {
            Ok((value, reply_fds)) => (Ok(value), reply_fds),
            Err(err) => (Err(err), Vec::new()),
        },
        "worker.status" => (
            status_worker(
                params,
                workers,
                queue_hold,
                status_refuse,
                status_errors,
                status_calls,
            ),
            Vec::new(),
        ),
        "worker.signal" => (signal_worker(params, workers), Vec::new()),
        "worker.attach_client" => match attach_worker(params, workers) {
            Ok((value, reply_fds)) => (Ok(value), reply_fds),
            Err(err) => (Err(err), Vec::new()),
        },
        _ => (Err((-32601, "Method not found".into())), Vec::new()),
    }
}

fn start_worker(
    params: Value,
    fds: Vec<OwnedFd>,
    runtime: &Path,
    workers: &Arc<Mutex<HashMap<String, FakeWorker>>>,
    counter: &Arc<Mutex<u64>>,
    queue_hold: &AtomicBool,
) -> std::result::Result<(Value, Vec<OwnedFd>), (i64, String)> {
    let io_mode = params["io_mode"].as_str().unwrap_or("stdio").to_owned();
    let pty = io_mode == "pty";
    let seq = {
        let mut c = counter.lock().unwrap();
        *c += 1;
        *c
    };
    let worker_id = format!("spawn-fake{seq}");
    let lease = format!("{seq:032x}");
    let nonce = format!("{seq:064x}");
    let slot = runtime.join("spawn").join(format!("fake{seq}"));
    fs::create_dir_all(&slot).unwrap();
    fs::set_permissions(&slot, fs::Permissions::from_mode(0o700)).unwrap();
    let spec = json!({
        "generation": 1,
        "boot_id": boot_id(),
        "argv_hex": params["argv_hex"],
        "cwd": params["worktree"],
        "env_hex": params["env_hex"],
        "mode": io_mode,
        "rows": params["rows"],
        "cols": params["cols"],
        "owner_nonce": nonce,
        "agent_id": AGENT_ID,
    });
    fs::write(
        slot.join("spawn-spec.json"),
        serde_json::to_string(&spec).unwrap(),
    )
    .unwrap();

    let (mut master_file, slave_file) = if pty {
        let (master, slave) = vivarium_sys::spawn::openpty().unwrap();
        let rows = params["rows"].as_u64().unwrap_or(24) as u16;
        let cols = params["cols"].as_u64().unwrap_or(80) as u16;
        let _ = vivarium_sys::spawn::set_window_size(master.as_raw_fd(), rows, cols);
        (Some(master), Some(slave))
    } else {
        (None, None)
    };

    let mut command = Command::new(env!("CARGO_BIN_EXE_vivarium"));
    command
        .arg("--vivarium-supervise")
        .arg(&slot)
        .env("PATH", std::env::var("PATH").unwrap_or_default());
    if pty {
        let slave = slave_file.expect("slave");
        command
            .stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave));
        let master_fd = master_file.as_ref().unwrap().as_raw_fd();
        unsafe {
            command.pre_exec(move || {
                if libc::dup2(master_fd, 3) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    } else {
        let mut fds = fds;
        let err_fd = fds.pop().expect("stderr fd");
        let out_fd = fds.pop().expect("stdout fd");
        let in_fd = fds.pop().expect("stdin fd");
        command
            .stdin(Stdio::from(File::from(in_fd)))
            .stdout(Stdio::from(File::from(out_fd)))
            .stderr(Stdio::from(File::from(err_fd)));
    }
    let mut supervisor = command.spawn().map_err(|e| (-32000, e.to_string()))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let ready: Value = loop {
        if let Ok(text) = fs::read_to_string(slot.join("ready.json")) {
            if let Ok(value) = serde_json::from_str::<Value>(&text) {
                break value;
            }
        }
        if Instant::now() >= deadline {
            let _ = supervisor.kill();
            return Err((-32000, "supervisor never ready".into()));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let go = json!({
        "generation": 1,
        "boot_id": ready["boot_id"],
        "supervisor_pid": ready["pid"],
        "supervisor_ticks": ready["ticks"],
    });
    fs::write(slot.join("go.json"), serde_json::to_string(&go).unwrap()).unwrap();
    // started.json is informational; poll briefly for the workload pid.
    let mut workload_pid = Value::Null;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(slot.join("started.json")) {
            if let Ok(started) = serde_json::from_str::<Value>(&text) {
                workload_pid = started["pid"].clone();
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let supervisor_pid = ready["pid"].as_u64().unwrap_or(0) as u32;
    let reply_fds = if pty {
        let master = master_file.as_ref().unwrap();
        vec![OwnedFd::from(master.try_clone().unwrap())]
    } else {
        Vec::new()
    };
    workers.lock().unwrap().insert(
        worker_id.clone(),
        FakeWorker {
            lease: lease.clone(),
            slot: slot.clone(),
            supervisor,
            master: master_file.take(),
            io_mode: io_mode.clone(),
        },
    );
    if queue_hold.load(Ordering::Relaxed) {
        return Ok((
            json!({
                "worker_id": worker_id,
                "agent_id": AGENT_ID,
                "lease_token": lease,
                "generation": 1,
                "supervisor_pid": supervisor_pid,
                "workload_pid": workload_pid,
                "io_mode": io_mode,
                "placement": "standalone",
                "launch": "daemon_spawn",
                "state": "queued",
            }),
            Vec::new(),
        ));
    }
    Ok((
        json!({
            "worker_id": worker_id,
            "agent_id": AGENT_ID,
            "lease_token": lease,
            "generation": 1,
            "supervisor_pid": supervisor_pid,
            "workload_pid": workload_pid,
            "io_mode": io_mode,
            "placement": "standalone",
            "launch": "daemon_spawn",
            "state": "running",
        }),
        reply_fds,
    ))
}

fn lease_check(
    params: &Value,
    workers: &Arc<Mutex<HashMap<String, FakeWorker>>>,
) -> std::result::Result<String, (i64, String)> {
    let worker_id = params["worker_id"].as_str().unwrap_or("").to_owned();
    let lease = params["lease"].as_str().unwrap_or("").to_owned();
    let map = workers.lock().unwrap();
    match map.get(&worker_id) {
        Some(worker) if worker.lease == lease => Ok(worker_id),
        Some(_) => Err((-32011, "lease token mismatch for worker".into())),
        None => Err((-32000, "unknown worker".into())),
    }
}

fn status_worker(
    params: Value,
    workers: &Arc<Mutex<HashMap<String, FakeWorker>>>,
    queue_hold: &AtomicBool,
    status_refuse: &AtomicBool,
    status_errors: &Arc<Mutex<VecDeque<(i64, String)>>>,
    status_calls: &AtomicUsize,
) -> MethodResult {
    status_calls.fetch_add(1, Ordering::Relaxed);
    let worker_id = lease_check(&params, workers)?;
    if let Some((code, message)) = status_errors.lock().unwrap().pop_front() {
        return Err((code, message));
    }
    if status_refuse.load(Ordering::Relaxed) {
        return Err((
            -32013,
            "capacity: Reservation of 256.00 MiB exceeds admission capacity of 200.00 MiB.".into(),
        ));
    }
    if queue_hold.load(Ordering::Relaxed) {
        return Ok(json!({
            "worker_id": worker_id,
            "agent_id": AGENT_ID,
            "state": "queued",
            "exit_code": Value::Null,
            "signal": Value::Null,
        }));
    }
    let slot = {
        let map = workers.lock().unwrap();
        map.get(&worker_id).unwrap().slot.clone()
    };
    if let Ok(text) = fs::read_to_string(slot.join("supervisor-status.json")) {
        if let Ok(status) = serde_json::from_str::<Value>(&text) {
            return Ok(json!({
                "worker_id": worker_id,
                "agent_id": AGENT_ID,
                "state": "exited",
                "exit_code": status["exit_code"],
                "signal": status["signal"],
            }));
        }
    }
    Ok(json!({
        "worker_id": worker_id,
        "agent_id": AGENT_ID,
        "state": "running",
        "exit_code": Value::Null,
        "signal": Value::Null,
    }))
}

fn signal_worker(params: Value, workers: &Arc<Mutex<HashMap<String, FakeWorker>>>) -> MethodResult {
    let worker_id = lease_check(&params, workers)?;
    let signal = params["signal"].as_i64().unwrap_or(15) as i32;
    let slot = {
        let map = workers.lock().unwrap();
        map.get(&worker_id).unwrap().slot.clone()
    };
    let text = fs::read_to_string(slot.join("started.json"))
        .map_err(|_| (-32000, "no started record".to_string()))?;
    let started: Value =
        serde_json::from_str(&text).map_err(|_| (-32000, "bad started record".to_string()))?;
    let pid = started["pid"].as_u64().unwrap_or(0) as u32;
    if pid != 0 {
        // SAFETY: pid from the supervisor's own started record.
        unsafe { libc::kill(pid as libc::pid_t, signal) };
    }
    Ok(json!({"ok": true, "signal": signal, "pid": pid}))
}

fn attach_worker(
    params: Value,
    workers: &Arc<Mutex<HashMap<String, FakeWorker>>>,
) -> std::result::Result<(Value, Vec<OwnedFd>), (i64, String)> {
    let worker_id = lease_check(&params, workers)?;
    let (value, fds) = {
        let map = workers.lock().unwrap();
        let worker = map.get(&worker_id).unwrap();
        let fds = if worker.io_mode == "pty" {
            match &worker.master {
                Some(master) => master
                    .try_clone()
                    .map(|dup| vec![OwnedFd::from(dup)])
                    .unwrap_or_default(),
                None => Vec::new(),
            }
        } else {
            Vec::new()
        };
        (
            json!({
                "worker_id": worker_id,
                "agent_id": AGENT_ID,
                "state": "running",
            }),
            fds,
        )
    };
    Ok((value, fds))
}

struct Fixture {
    _root: TempDir,
    runtime: PathBuf,
    config: PathBuf,
    state: PathBuf,
    worktree: PathBuf,
    daemon: FakeDaemon,
}

impl Fixture {
    fn new() -> Self {
        let root = tempdir().unwrap();
        let base = root.path();
        for dir in ["runtime", "config", "state", "work"] {
            fs::create_dir_all(base.join(dir)).unwrap();
            fs::set_permissions(base.join(dir), fs::Permissions::from_mode(0o700)).unwrap();
        }
        let runtime = base.join("runtime");
        let daemon = FakeDaemon::start(&runtime);
        Self {
            runtime,
            config: base.join("config"),
            state: base.join("state"),
            worktree: base.join("work"),
            daemon,
            _root: root,
        }
    }

    fn command(&self, mode: &str, argv: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_vivarium"));
        cmd.arg("run")
            .arg("codex")
            .arg("--mode")
            .arg(mode)
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("XDG_CONFIG_HOME", &self.config)
            .env("XDG_STATE_HOME", &self.state)
            .current_dir(&self.worktree)
            .arg("--")
            .args(argv);
        cmd
    }

    fn write_script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.worktree.join(name);
        fs::write(&path, body).unwrap();
        path
    }
}

fn read_exact(file: &File, want: usize, timeout: Duration) -> Vec<u8> {
    let deadline = Instant::now() + timeout;
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    let mut reader = file;
    while out.len() < want {
        assert!(
            Instant::now() < deadline,
            "read deadline ({want}, got {})",
            out.len()
        );
        let mut pfd = libc::pollfd {
            fd: file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert!(unsafe { libc::poll(&mut pfd, 1, 100) } >= 0);
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => panic!("read: {e}"),
        }
    }
    out
}

fn read_until(file: &File, needle: &str, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    let mut text = String::new();
    let mut buf = [0u8; 4096];
    let mut reader = file;
    while !text.contains(needle) {
        assert!(
            Instant::now() < deadline,
            "never saw {needle:?} in {text:?}"
        );
        let mut pfd = libc::pollfd {
            fd: file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert!(unsafe { libc::poll(&mut pfd, 1, 100) } >= 0);
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => text.push_str(&String::from_utf8_lossy(&buf[..n])),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => panic!("read: {e}"),
        }
    }
    text
}

#[test]
fn exec2_daemon_absent_exits_75() {
    let mut fx = Fixture::new();
    std::fs::remove_file(fx.daemon.socket.clone()).ok();
    fx.daemon.stop.store(true, Ordering::Relaxed);
    let _ = UnixStream::connect(&fx.daemon.socket);
    if let Some(handle) = fx.daemon.handle.take() {
        let _ = handle.join();
    }
    drop(fx.daemon.handle.take());
    let output = fx.command("stdio", &["/bin/cat"]).output().unwrap();
    assert_eq!(output.status.code(), Some(75));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "vivarium: daemon unavailable\n"
    );
}

#[test]
fn exec2_stdio_cat_echo_and_clean_exit() {
    let fx = Fixture::new();
    let mut child = fx
        .command("stdio", &["/bin/cat"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = unsafe { File::from_raw_fd(child.stdout.take().unwrap().into_raw_fd()) };
    let payload = b"hello\x00binary\xffworld";
    stdin.write_all(payload).unwrap();
    let got = read_exact(&stdout, payload.len(), Duration::from_secs(10));
    assert_eq!(got, payload);
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
}

#[test]
fn exec2_stdio_exit_code_42_and_signal_reraise() {
    let fx = Fixture::new();
    let output = fx
        .command("stdio", &["/bin/sh", "-c", "exit 42"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(42), "{output:?}");
    assert!(output.stdout.is_empty(), "wrapper wrote to stdout");
    let output = fx
        .command("stdio", &["/bin/sh", "-c", "kill -TERM $$"])
        .output()
        .unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(output.status.signal(), Some(libc::SIGTERM), "{output:?}");
}

#[test]
fn exec2_stdio_reconnect_after_daemon_restart() {
    let mut fx = Fixture::new();
    let script = fx.write_script(
        "restart.py",
        "import sys, time\nprint('started', flush=True)\ntime.sleep(0.8)\nprint('done', flush=True)\nsys.exit(7)\n",
    );
    let mut child = fx
        .command(
            "stdio",
            &["/usr/bin/python3", "-I", script.to_str().unwrap()],
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = unsafe { File::from_raw_fd(child.stdout.take().unwrap().into_raw_fd()) };
    let text = read_until(&stdout, "started", Duration::from_secs(10));
    assert!(text.contains("started"), "{text}");
    fx.daemon.restart();
    // Drain the taken stdout File until the client exits (its
    // wait_with_output stdout would be empty by construction).
    let mut rest = String::new();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match child.try_wait().unwrap() {
            Some(_) => break,
            None => {
                let mut pfd = libc::pollfd {
                    fd: stdout.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                if unsafe { libc::poll(&mut pfd, 1, 100) } > 0 {
                    let mut buf = [0u8; 4096];
                    let mut reader = &stdout;
                    match reader.read(&mut buf) {
                        Ok(0) => {}
                        Ok(n) => rest.push_str(&String::from_utf8_lossy(&buf[..n])),
                        Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => {}
                    }
                }
                assert!(
                    Instant::now() < deadline,
                    "client never exited after restart: {rest:?}"
                );
            }
        }
    }
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(7), "{status:?}");
    assert!(rest.contains("done"), "stdout after restart: {rest}");
}

const TTY_WORKLOAD: &str = r#"import os, shutil, signal, sys
print(f"isatty={os.isatty(0)},{os.isatty(1)},{os.isatty(2)}", flush=True)
print(f"ttyname={os.ttyname(0)}", flush=True)
def report():
    size = shutil.get_terminal_size()
    print(f"size={size.columns}x{size.lines}", flush=True)
report()
def on_winch(signum, frame):
    report()
signal.signal(signal.SIGWINCH, on_winch)
signal.signal(signal.SIGINT, signal.SIG_DFL)
print("ready", flush=True)
while True:
    try:
        line = sys.stdin.buffer.readline()
    except OSError:
        break
    if not line:
        break
    sys.stdout.buffer.write(b"echo:" + line)
    sys.stdout.buffer.flush()
"#;

const PTY_HARNESS: &str = r#"import fcntl, os, pty, select, signal, struct, subprocess, sys, termios, time
master, slave = pty.openpty()
slave_name = os.ttyname(slave)
def preexec():
    os.setsid()
    fd = os.open(slave_name, os.O_RDWR)
    fcntl.ioctl(fd, termios.TIOCSCTTY, 0)
    os.tcsetpgrp(fd, os.getpgrp())
    os.close(fd)
proc = subprocess.Popen(sys.argv[1:], stdin=slave, stdout=slave, stderr=slave, preexec_fn=preexec, env=dict(os.environ))
os.close(slave)
def set_size(fd, rows, cols):
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
set_size(master, 24, 80)
out = b""
def read_until(needle, timeout=15):
    global out
    deadline = time.time() + timeout
    while needle.encode() not in out:
        assert time.time() < deadline, f"never saw {needle!r} in {out!r}"
        r, _, _ = select.select([master], [], [], 0.2)
        if r:
            try:
                data = os.read(master, 4096)
            except OSError:
                break
            if not data:
                break
            out += data
read_until("ready")
print(out.decode(errors="replace"), flush=True)
set_size(master, 40, 132)
try:
    os.killpg(proc.pid, signal.SIGWINCH)
except Exception:
    try:
        os.kill(proc.pid, signal.SIGWINCH)
    except Exception:
        pass
read_until("size=132x40")
print("WINCH_OK", flush=True)
os.write(master, b"hello\n")
read_until("echo:hello")
print("ECHO_OK", flush=True)
os.write(master, b"\x03")
rc = proc.wait(timeout=15)
print(out.decode(errors="replace"), flush=True)
print(f"HARNESS_RC={rc}", flush=True)
"#;

#[test]
fn exec2_pty_isatty_winch_ctrl_c() {
    let fx = Fixture::new();
    let workload = fx.write_script("tty-workload.py", TTY_WORKLOAD);
    let harness = fx.write_script("pty-harness.py", PTY_HARNESS);
    let mut cmd = Command::new("/usr/bin/python3");
    cmd.arg("-I")
        .arg(&harness)
        .arg(env!("CARGO_BIN_EXE_vivarium"))
        .arg("run")
        .arg("codex")
        .arg("--mode")
        .arg("pty")
        .arg("--")
        .arg("/usr/bin/python3")
        .arg("-I")
        .arg(&workload)
        .env("XDG_RUNTIME_DIR", &fx.runtime)
        .env("XDG_CONFIG_HOME", &fx.config)
        .env("XDG_STATE_HOME", &fx.state)
        .current_dir(&fx.worktree)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).replace('\r', "");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "harness failed: {stdout} {stderr}");
    assert!(stdout.contains("isatty=True,True,True"), "{stdout}");
    assert!(stdout.contains("ttyname=/dev/pts/"), "{stdout}");
    assert!(stdout.contains("size=80x24"), "{stdout}");
    assert!(stdout.contains("WINCH_OK"), "{stdout}");
    assert!(stdout.contains("size=132x40"), "{stdout}");
    assert!(stdout.contains("echo:hello"), "{stdout}");
    assert!(
        stdout.contains("HARNESS_RC=-2"),
        "^C must kill the client by SIGINT: {stdout}"
    );
}

#[test]
fn d7_queued_pty_polls_slowly_and_sigint_exits_130() {
    let fx = Fixture::new();
    fx.daemon.queue_hold.store(true, Ordering::Relaxed);
    let mut child = fx
        .command("pty", &["/bin/cat"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Wait until the CLI is polling status in the queued loop.
    let deadline = Instant::now() + Duration::from_secs(10);
    while fx.daemon.status_calls.load(Ordering::Relaxed) == 0 {
        assert!(Instant::now() < deadline, "CLI never polled status");
        if child.try_wait().unwrap().is_some() {
            panic!("CLI exited before queueing");
        }
        thread::sleep(Duration::from_millis(20));
    }
    let before = fx.daemon.status_calls.load(Ordering::Relaxed);
    thread::sleep(Duration::from_millis(1200));
    let during = fx
        .daemon
        .status_calls
        .load(Ordering::Relaxed)
        .saturating_sub(before);
    assert!(
        during < 50,
        "queued loop must pace status polls, saw {during} in 1.2s (busy spin)"
    );
    // SAFETY: child is our own process.
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) };
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("CLI did not exit promptly on SIGINT while queued");
        }
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(
        status.code(),
        Some(130),
        "SIGINT while queued must exit 128+2 promptly, got {status:?}"
    );
}

#[test]
fn d9_cli_rejected_queue_exits_78_promptly() {
    for mode in ["stdio", "pty"] {
        let fx = Fixture::new();
        fx.daemon.queue_hold.store(true, Ordering::Relaxed);
        fx.daemon.status_refuse.store(true, Ordering::Relaxed);
        let mut child = fx
            .command(mode, &["/bin/cat"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                panic!("{mode} CLI must exit promptly when the queued spawn is rejected");
            }
            thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(
            status.code(),
            Some(78),
            "{mode} CLI must exit with the capacity-refusal code 78, got {status:?}"
        );
    }
}

#[test]
fn rd9b_running_stdio_survives_transient_status_errors() {
    let fx = Fixture::new();
    *fx.daemon.status_errors.lock().unwrap() = VecDeque::from([
        (-32001, "vivarium daemon is busy, retry".to_string()),
        (
            -32000,
            "vivarium daemon connection capacity reached".to_string(),
        ),
        (
            -32002,
            "vivarium daemon did not answer in time; the operation may still complete, check `vivarium ls`"
                .to_string(),
        ),
    ]);
    let mut child = fx
        .command("stdio", &["/bin/cat"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = unsafe { File::from_raw_fd(child.stdout.take().unwrap().into_raw_fd()) };
    let payload = b"hello\x00binary\xffworld";
    stdin.write_all(payload).unwrap();
    let got = read_exact(&stdout, payload.len(), Duration::from_secs(10));
    assert_eq!(got, payload);
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "transient status errors must not kill a running workload: {output:?}"
    );
}
