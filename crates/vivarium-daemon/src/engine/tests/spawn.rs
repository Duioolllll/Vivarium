use super::*;

// --- DaemonSpawn (worker.start/signal/status/attach_client) ---

use std::fs::File as StdFile;
use std::io::Read as _;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt as _;

const FAKE_SUPERVISOR_PY: &str = r#"#!/usr/bin/python3
import fcntl, json, os, signal, socket, subprocess, sys, threading, time
from pathlib import Path
slot = Path(sys.argv[2])
spec = json.loads((slot / "spawn-spec.json").read_text())
def ticks(pid):
    data = Path(f"/proc/{pid}/stat").read_text()
    return int(data.rsplit(") ", 1)[1].split()[19])
boot = Path("/proc/sys/kernel/random/boot_id").read_text().strip()
pid = os.getpid()
cgroup = ""
for line in Path(f"/proc/{pid}/cgroup").read_text().splitlines():
    parts = line.split(":", 2)
    if len(parts) == 3 and parts[2]:
        cgroup = parts[2]
ready = {"pid": pid, "ticks": ticks(pid), "cgroup": cgroup, "boot_id": boot}
(slot / "ready.json").write_text(json.dumps(ready))
is_pty = spec["mode"] == "pty"
if is_pty:
    def serve():
        path = str(slot / "master.sock")
        try:
            os.unlink(path)
        except FileNotFoundError:
            pass
        srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        srv.bind(path)
        srv.listen(4)
        while True:
            try:
                conn, _ = srv.accept()
            except OSError:
                return
            try:
                socket.send_fds(conn, [b"M"], [3])
            except OSError:
                pass
            conn.close()
    threading.Thread(target=serve, daemon=True).start()
deadline = time.time() + 30
go = None
while time.time() < deadline:
    gp = slot / "go.json"
    if gp.exists():
        try:
            go = json.loads(gp.read_text())
            break
        except Exception:
            pass
    time.sleep(0.01)
if go is None:
    sys.exit(3)
def dec(h):
    return bytes.fromhex(h)
argv = [dec(a) for a in spec["argv_hex"]]
env = {}
for k, v in spec["env_hex"]:
    env[dec(k).decode("utf-8", "surrogateescape")] = dec(v).decode("utf-8", "surrogateescape")
env["VIVARIUM_OWNER_NONCE"] = spec["owner_nonce"]
env["VIVARIUM_AGENT_ID"] = spec["agent_id"]
env.setdefault("PATH", "/usr/bin:/bin")
def preexec():
    if is_pty:
        os.setsid()
        import termios
        fcntl.ioctl(0, termios.TIOCSCTTY, 0)
        os.tcsetpgrp(0, os.getpgrp())
child = subprocess.Popen(argv, cwd=spec["cwd"], env=env, preexec_fn=preexec if is_pty else None)
try:
    wt = ticks(child.pid)
except Exception:
    wt = None
(slot / "started.json").write_text(json.dumps({"pid": child.pid, "ticks": wt}))
def forward(signum, frame):
    try:
        os.kill(child.pid, signum)
    except OSError:
        pass
def hangup(signum, frame):
    try:
        os.close(3)
    except OSError:
        pass
    forward(signal.SIGHUP, frame)
for sig in (signal.SIGHUP, signal.SIGTERM, signal.SIGUSR1):
    signal.signal(sig, forward)
if is_pty:
    signal.signal(signal.SIGUSR2, hangup)
    for sig in (signal.SIGINT, signal.SIGQUIT, signal.SIGTSTP, signal.SIGTTIN, signal.SIGTTOU):
        signal.signal(sig, signal.SIG_IGN)
else:
    for sig in (signal.SIGINT, signal.SIGQUIT, signal.SIGUSR2):
        signal.signal(sig, forward)
rc = child.wait()
if rc < 0:
    raw = -rc
    code = None
    sig = -rc
else:
    raw = rc << 8
    code = rc
    sig = None
status = {"generation": spec["generation"], "boot_id": boot, "root_pid": pid, "root_start_ticks": ready["ticks"], "workload_pid": child.pid, "workload_start_ticks": wt, "exit_code": code, "signal": sig, "raw_status": raw, "ended_at": int(time.time())}
(slot / "supervisor-status.json").write_text(json.dumps(status))
(slot / "exited").write_text(str(raw))
"#;

const FAKE_SYSTEMD_RUN: &str = r#"#!/usr/bin/python3
import os, signal, sys
for sig in range(1, 32):
    try:
        signal.signal(sig, signal.SIG_DFL)
    except Exception:
        pass
args = sys.argv[1:]
sep = args.index("--")
opts, cmd = args[:sep], args[sep + 1:]
env = dict(os.environ)
i = 0
while i < len(opts):
    a = opts[i]
    if a.startswith("--setenv="):
        k, v = a[9:].split("=", 1)
        env[k] = v
    elif a == "--unit":
        i += 1
    i += 1
import json as _json
_log = os.environ.get("FAKE_SYSTEMD_RUN_LOG")
if _log:
    with open(_log, "a") as fh:
        fh.write(_json.dumps(sys.argv[1:]) + "\n")
cmd = [c.replace("$$", "$") for c in cmd]
os.execvpe(cmd[0], cmd, env)
"#;

static SPAWN_TEST_LOCK: Mutex<()> = Mutex::new(());

struct PathGuard {
    saved: Option<std::ffi::OsString>,
}

impl PathGuard {
    fn prepend(dir: &Path) -> Self {
        // Isolate PATH to the shim dir + system bins: inheriting the
        // host PATH makes install_shims scan slow drvfs mounts
        // (R3 launch exceeded the 1 s completion budget).
        let saved = std::env::var_os("PATH");
        std::env::set_var("PATH", format!("{}:/usr/bin:/bin", dir.display()));
        Self { saved }
    }
}

impl Drop for PathGuard {
    fn drop(&mut self) {
        match &self.saved {
            Some(value) => std::env::set_var("PATH", value),
            None => std::env::remove_var("PATH"),
        }
    }
}

struct SpawnFixture {
    _dir: TempDir,
    engine: Engine<FakePlatform>,
    backend: FakePlatform,
    _path: PathGuard,
    _lock: std::sync::MutexGuard<'static, ()>,
}

fn hex_of(parts: &[Vec<u8>]) -> Vec<String> {
    parts
        .iter()
        .map(|part| part.iter().map(|b| format!("{b:02x}")).collect())
        .collect()
}

impl SpawnFixture {
    fn new() -> Self {
        Self::new_with_config("[agents.codex]\ncmd=\"cat\"\nmemory_reserve_mb=256\n")
    }

    fn new_with_config(config: &str) -> Self {
        let lock = SPAWN_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        std::fs::write(&paths.config, config).unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let shim = bin.join("systemd-run");
        std::fs::write(&shim, FAKE_SYSTEMD_RUN).unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        let supervisor = dir.path().join("fake-supervisor.py");
        std::fs::write(&supervisor, FAKE_SUPERVISOR_PY).unwrap();
        std::fs::set_permissions(&supervisor, std::fs::Permissions::from_mode(0o755)).unwrap();
        let backend = FakePlatform::default();
        backend.0.lock().unwrap().supervisor_program = Some(supervisor);
        let path = PathGuard::prepend(&bin);
        let engine = Engine::new(backend.clone(), paths).unwrap();
        Self {
            _dir: dir,
            engine,
            backend,
            _path: path,
            _lock: lock,
        }
    }

    fn paths(&self) -> Paths {
        paths(&self._dir)
    }

    fn start(
        &mut self,
        client: u64,
        argv: Vec<Vec<u8>>,
        io_mode: &str,
        fds: Vec<OwnedFd>,
        extra: Value,
    ) -> Result<Reply, RpcError> {
        let mut params = json!({
            "agent": "codex",
            "worktree": self._dir.path(),
            "pid": std::process::id(),
            "argv_hex": hex_of(&argv),
            "io_mode": io_mode,
            "idempotency_key": format!("spawn-key-{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or_default()),
            "rows": 24,
            "cols": 80,
        });
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().cloned().unwrap_or_default());
        self.engine
            .handle_with_fds(client, "worker.start", params, fds, None)
    }

    fn status(&mut self, worker_id: &str, lease: &str) -> Result<Value, RpcError> {
        match self.engine.handle(
            0,
            "worker.status",
            json!({"worker_id": worker_id, "lease": lease}),
        )? {
            Reply::Value(value) => Ok(value),
            _ => panic!("unexpected status reply"),
        }
    }

    fn wait_exited(&mut self, worker_id: &str, lease: &str) -> Value {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            self.engine.reconcile_spawns();
            let status = self.status(worker_id, lease).expect("status");
            if status["state"].as_str() == Some("exited") {
                return status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "worker {worker_id} never exited: {status}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn cloexec_pipe() -> (StdFile, StdFile) {
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
    (unsafe { StdFile::from_raw_fd(fds[0]) }, unsafe {
        StdFile::from_raw_fd(fds[1])
    })
}

fn read_exact_deadline(mut file: &StdFile, want: usize, timeout: Duration) -> Vec<u8> {
    let deadline = std::time::Instant::now() + timeout;
    let mut out = Vec::new();
    let mut chunk = [0u8; 16384];
    while out.len() < want {
        assert!(
            std::time::Instant::now() < deadline,
            "read deadline ({want} bytes, got {})",
            out.len()
        );
        let mut pfd = libc::pollfd {
            fd: file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, 100) };
        assert!(rc >= 0);
        if rc == 0 {
            continue;
        }
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => panic!("read: {e}"),
        }
    }
    out
}

fn read_until_deadline(mut file: &StdFile, needle: &str, timeout: Duration) -> String {
    let deadline = std::time::Instant::now() + timeout;
    let mut text = String::new();
    let mut chunk = [0u8; 4096];
    while !text.contains(needle) {
        assert!(
            std::time::Instant::now() < deadline,
            "never saw {needle:?} in {text:?}"
        );
        let mut pfd = libc::pollfd {
            fd: file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, 100) };
        assert!(rc >= 0);
        if rc == 0 {
            continue;
        }
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => text.push_str(&String::from_utf8_lossy(&chunk[..n]).replace('\r', "")),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => panic!("read: {e}"),
        }
    }
    text
}

#[test]
fn daemon_spawn_stdio_round_trip_and_exit() {
    let mut fx = SpawnFixture::new();
    let (in_read, mut in_write) = cloexec_pipe();
    let (out_read, out_write) = cloexec_pipe();
    let err_write = out_write.try_clone().unwrap();
    let reply = fx
        .start(
            7,
            vec![b"/bin/cat".to_vec()],
            "stdio",
            vec![
                OwnedFd::from(in_read),
                OwnedFd::from(out_write),
                OwnedFd::from(err_write),
            ],
            json!({}),
        )
        .unwrap();
    let Reply::Value(started) = reply else {
        panic!("expected value reply");
    };
    let worker_id = started["worker_id"].as_str().unwrap().to_owned();
    let lease = started["lease_token"].as_str().unwrap().to_owned();
    assert!(worker_id.starts_with("spawn-"), "{worker_id}");
    let agent_id = started["agent_id"].as_str().unwrap().to_owned();
    let fields = fx
        .engine
        .store
        .ownership_fields(&AgentId(agent_id.clone()))
        .unwrap()
        .unwrap();
    assert_eq!(fields.leg, "supervised");
    assert_eq!(fields.launch, "daemon_spawn");
    assert_eq!(
        fields.root_pid.map(|p| p as u64),
        started["supervisor_pid"].as_u64()
    );

    let payload = b"hello\x00binary\xffspawn";
    in_write.write_all(payload).unwrap();
    let got = read_exact_deadline(&out_read, payload.len(), Duration::from_secs(10));
    assert_eq!(got, payload);
    drop(in_write);
    let status = fx.wait_exited(&worker_id, &lease);
    assert_eq!(status["exit_code"], json!(0));
    assert_eq!(status["signal"], Value::Null);
    let rows = fx.engine.store.reservations().unwrap();
    assert_eq!(rows.len(), 1, "exactly one reservation (A-4)");
    // Wrong lease refused on status and signal.
    let err = fx.engine.handle(
        0,
        "worker.status",
        json!({"worker_id": worker_id, "lease": "deadbeef"}),
    );
    assert_eq!(err.unwrap_err().code, -32011);
}

#[test]
fn daemon_spawn_client_loss_term_then_kill() {
    let mut fx = SpawnFixture::new();
    let marker = fx._dir.path().join("term-marker");
    let script = fx._dir.path().join("ignore-term.py");
    std::fs::write(
        &script,
        "import signal, sys, time\n\
         marker = sys.argv[1]\n\
         def on_term(signum, frame):\n    open(marker, 'a').write('term\\n')\n\
         signal.signal(signal.SIGTERM, on_term)\n\
         open(marker + '.ready', 'w').write('ready')\n\
         while True:\n    time.sleep(0.05)\n",
    )
    .unwrap();
    let (in_read, _in_write) = cloexec_pipe();
    let (out_read, out_write) = cloexec_pipe();
    let err_write = out_write.try_clone().unwrap();
    let reply = fx
        .start(
            7,
            vec![
                b"/usr/bin/python3".to_vec(),
                b"-I".to_vec(),
                script.as_os_str().as_encoded_bytes().to_vec(),
                marker.as_os_str().as_encoded_bytes().to_vec(),
            ],
            "stdio",
            vec![
                OwnedFd::from(in_read),
                OwnedFd::from(out_write),
                OwnedFd::from(err_write),
            ],
            json!({}),
        )
        .unwrap();
    let Reply::Value(started) = reply else {
        panic!("expected value reply");
    };
    let worker_id = started["worker_id"].as_str().unwrap().to_owned();
    let lease = started["lease_token"].as_str().unwrap().to_owned();
    let _ = out_read;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !marker.with_extension("ready").exists()
        && !std::path::Path::new(&format!("{}.ready", marker.display())).exists()
    {
        assert!(std::time::Instant::now() < deadline, "workload never ready");
        std::thread::sleep(Duration::from_millis(25));
    }
    // Client loss: SIGTERM first (workload records it, stays alive).
    fx.engine.spawn_detached(7);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if marker.exists() {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "TERM never delivered");
        std::thread::sleep(Duration::from_millis(25));
    }
    let status = fx.status(&worker_id, &lease).unwrap();
    assert_eq!(
        status["state"],
        json!("running"),
        "TERM-ignoring workload must survive grace: {status}"
    );
    // Grace expiry -> kill phase.
    if let Some(worker) = fx.engine.spawns.get_mut(&worker_id) {
        worker.term_at = Some(std::time::Instant::now() - Duration::from_secs(10));
    }
    fx.engine.reconcile_spawns();
    let status = fx.wait_exited(&worker_id, &lease);
    assert_eq!(status["state"], json!("exited"));
    assert!(
        marker.exists(),
        "TERM marker proves SIGTERM preceded the kill"
    );
}

#[test]
fn daemon_spawn_restart_delivers_exit_and_lease_checks() {
    let mut fx = SpawnFixture::new();
    let (in_read, _in_write) = cloexec_pipe();
    let (_out_read, out_write) = cloexec_pipe();
    let err_write = out_write.try_clone().unwrap();
    let reply = fx
        .start(
            7,
            vec![
                b"/bin/sh".to_vec(),
                b"-c".to_vec(),
                b"sleep 0.3; exit 7".to_vec(),
            ],
            "stdio",
            vec![
                OwnedFd::from(in_read),
                OwnedFd::from(out_write),
                OwnedFd::from(err_write),
            ],
            json!({}),
        )
        .unwrap();
    let Reply::Value(started) = reply else {
        panic!("expected value reply");
    };
    let worker_id = started["worker_id"].as_str().unwrap().to_owned();
    let lease = started["lease_token"].as_str().unwrap().to_owned();
    let agent_id = started["agent_id"].as_str().unwrap().to_owned();
    let slot = fx._dir.path().join("runtime").join("spawn").join(&agent_id);
    // Simulated daemon restart: drop engine1, supervisor survives.
    let backend = fx.backend.clone();
    let dir_paths = fx.paths();
    drop(fx.engine);
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while !slot.join("supervisor-status.json").exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "supervisor never finished"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    std::thread::sleep(Duration::from_millis(200));
    let mut engine2 = Engine::new(backend, dir_paths).unwrap();
    engine2.reconcile_spawns();
    let Reply::Value(status) = engine2
        .handle(
            0,
            "worker.status",
            json!({"worker_id": worker_id, "lease": lease}),
        )
        .unwrap()
    else {
        panic!("expected value reply");
    };
    assert_eq!(status["state"], json!("exited"), "{status}");
    assert_eq!(status["exit_code"], json!(7), "{status}");
    // Wrong lease refused on attach; right lease attaches.
    let err = engine2.handle_with_fds(
        9,
        "worker.attach_client",
        json!({"worker_id": worker_id, "lease": "deadbeef"}),
        Vec::new(),
        None,
    );
    assert_eq!(err.unwrap_err().code, -32011);
    let attached = engine2
        .handle_with_fds(
            9,
            "worker.attach_client",
            json!({"worker_id": worker_id, "lease": lease}),
            Vec::new(),
            None,
        )
        .unwrap();
    assert!(matches!(attached, Reply::Value(_)));
}

const TTY_ECHO_PY: &str = r#"import os, shutil, signal, sys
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

#[test]
fn daemon_spawn_pty_master_winch_ctrl_c() {
    let mut fx = SpawnFixture::new();
    let script = fx._dir.path().join("tty-echo.py");
    std::fs::write(&script, TTY_ECHO_PY).unwrap();
    let reply = fx
        .start(
            7,
            vec![
                b"/usr/bin/python3".to_vec(),
                b"-I".to_vec(),
                script.as_os_str().as_encoded_bytes().to_vec(),
            ],
            "pty",
            Vec::new(),
            json!({"pty_hold_s": 1}),
        )
        .unwrap();
    let (started, master_fds) = match reply {
        Reply::ValueWithFds(value, fds) => (value, fds),
        _ => panic!("expected pty master fd reply"),
    };
    let worker_id = started["worker_id"].as_str().unwrap().to_owned();
    let lease = started["lease_token"].as_str().unwrap().to_owned();
    let master = StdFile::from(master_fds.into_iter().next().unwrap());
    let text = read_until_deadline(&master, "ready", Duration::from_secs(10));
    assert!(text.contains("isatty=True,True,True"), "{text}");
    assert!(text.contains("ttyname=/dev/pts/"), "{text}");
    assert!(text.contains("size=80x24"), "{text}");
    vivarium_sys::spawn::set_window_size(master.as_raw_fd(), 40, 132).unwrap();
    let text = read_until_deadline(&master, "size=132x40", Duration::from_secs(5));
    assert!(text.contains("size=132x40"), "{text}");
    let mut writer = master.try_clone().unwrap();
    writer.write_all(b"hello\n").unwrap();
    let text = read_until_deadline(&master, "echo:hello", Duration::from_secs(5));
    assert!(text.contains("echo:hello"), "{text}");
    writer.write_all(b"\x03").unwrap();
    let status = fx.wait_exited(&worker_id, &lease);
    assert_eq!(status["signal"], json!(2), "{status}");
}

#[test]
fn daemon_spawn_pty_hold_expiry_hangup() {
    let mut fx = SpawnFixture::new();
    let script = fx._dir.path().join("tty-echo.py");
    std::fs::write(&script, TTY_ECHO_PY).unwrap();
    let reply = fx
        .start(
            7,
            vec![
                b"/usr/bin/python3".to_vec(),
                b"-I".to_vec(),
                script.as_os_str().as_encoded_bytes().to_vec(),
            ],
            "pty",
            Vec::new(),
            json!({"pty_hold_s": 1}),
        )
        .unwrap();
    let (started, master_fds) = match reply {
        Reply::ValueWithFds(value, fds) => (value, fds),
        _ => panic!("expected pty master fd reply"),
    };
    let worker_id = started["worker_id"].as_str().unwrap().to_owned();
    let lease = started["lease_token"].as_str().unwrap().to_owned();
    drop(master_fds);
    let _ = fx.status(&worker_id, &lease).unwrap();
    fx.engine.spawn_detached(7);
    fx.engine.reconcile_spawns();
    let status = fx.status(&worker_id, &lease).unwrap();
    assert_eq!(
        status["state"],
        json!("running"),
        "hold window must keep the workload: {status}"
    );
    if let Some(worker) = fx.engine.spawns.get_mut(&worker_id) {
        worker.detached_at = Some(std::time::Instant::now() - Duration::from_secs(5));
    }
    fx.engine.reconcile_spawns();
    let status = fx.wait_exited(&worker_id, &lease);
    assert_eq!(status["state"], json!("exited"), "{status}");
}

#[test]
fn daemon_spawn_slow_consumer_does_not_block_daemon() {
    let mut fx = SpawnFixture::new();
    let (in_read, mut in_write) = cloexec_pipe();
    let (out_read, out_write) = cloexec_pipe();
    let err_write = out_write.try_clone().unwrap();
    let reply = fx
        .start(
            7,
            vec![b"/bin/cat".to_vec()],
            "stdio",
            vec![
                OwnedFd::from(in_read),
                OwnedFd::from(out_write),
                OwnedFd::from(err_write),
            ],
            json!({}),
        )
        .unwrap();
    let Reply::Value(started) = reply else {
        panic!("expected value reply");
    };
    let worker_id = started["worker_id"].as_str().unwrap().to_owned();
    let lease = started["lease_token"].as_str().unwrap().to_owned();
    let total = 8 * 1024 * 1024usize;
    let writer = thread::spawn(move || {
        let chunk = vec![0x5au8; 65536];
        let mut written = 0usize;
        while written < total {
            if in_write.write_all(&chunk).is_err() {
                break;
            }
            written += chunk.len();
        }
        drop(in_write);
        written
    });
    std::thread::sleep(Duration::from_millis(400));
    let began = std::time::Instant::now();
    let status = fx.status(&worker_id, &lease).unwrap();
    assert!(
        began.elapsed() < Duration::from_secs(2),
        "status blocked behind slow consumer"
    );
    assert_eq!(status["state"], json!("running"));
    let got = read_exact_deadline(&out_read, total, Duration::from_secs(15));
    assert_eq!(got.len(), total);
    assert_eq!(writer.join().unwrap(), total);
    let status = fx.wait_exited(&worker_id, &lease);
    assert_eq!(status["exit_code"], json!(0));
}

#[test]
fn daemon_spawn_queues_until_capacity_frees_then_spawns_once() {
    // PM F8 regression: with capacity that does not fit, a
    // DaemonSpawn queues on the shared Admission queue and does
    // NOT spawn; once capacity frees, it spawns exactly once.
    // (Fails before the queue wiring: worker.start either refused
    // outright or spawned unconditionally.)
    let mut fx = SpawnFixture::new();
    // Starve admission: host available far below headroom+reserve.
    fx.backend.0.lock().unwrap().available = Some(300 * MIB);
    let (in_read, mut in_write) = cloexec_pipe();
    let (out_read, out_write) = cloexec_pipe();
    let err_write = out_write.try_clone().unwrap();
    let fds = vec![
        OwnedFd::from(in_read),
        OwnedFd::from(out_write),
        OwnedFd::from(err_write),
    ];
    let started_reply = fx
        .start(7, vec![b"/bin/cat".to_vec()], "stdio", fds, json!({}))
        .unwrap();
    let Reply::Value(started) = started_reply else {
        panic!("worker.start must return a value");
    };
    let worker_id = started["worker_id"].as_str().unwrap().to_owned();
    let lease = started["lease_token"].as_str().unwrap().to_owned();
    assert_eq!(
        started["state"],
        json!("queued"),
        "must queue, got {started}"
    );
    let worker = fx
        .engine
        .spawns
        .get(&worker_id)
        .expect("queued worker tracked");
    assert!(
        worker.pending.is_some(),
        "spawn must be pending, not launched"
    );
    assert_eq!(
        worker.supervisor_pid, 0,
        "no supervisor may exist while queued"
    );
    assert!(
        !worker.slot_dir.join("ready.json").exists(),
        "no supervisor may start before admission"
    );
    let rows = fx.engine.store.reservations().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].state,
        vivarium_core::runtime_model::ReservationState::Queued,
        "persisted reservation stays Queued until admission"
    );

    // Capacity frees up: tick promotion spawns exactly once.
    fx.backend.0.lock().unwrap().available = Some(7000 * MIB);
    fx.engine.reconcile_spawns();
    let worker = fx
        .engine
        .spawns
        .get(&worker_id)
        .expect("worker still tracked");
    assert!(
        worker.pending.is_none(),
        "admitted spawn must leave the queue"
    );
    assert_ne!(
        worker.supervisor_pid, 0,
        "supervisor must exist after admission"
    );
    assert_eq!(fx.engine.spawns.len(), 1, "exactly one spawn");
    assert_eq!(fx.engine.store.reservations().unwrap().len(), 1);
    let status = fx.status(&worker_id, &lease).unwrap();
    assert_eq!(status["state"], json!("running"), "{status}");

    // The queued launch works end-to-end (fds held across the wait).
    in_write.write_all(b"after-queue").unwrap();
    let got = read_exact_deadline(&out_read, b"after-queue".len(), Duration::from_secs(10));
    assert_eq!(got, b"after-queue");
    drop(in_write);
    let status = fx.wait_exited(&worker_id, &lease);
    assert_eq!(status["exit_code"], json!(0));
}

struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total: u64,
}

const K256: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buffer: [0; 64],
            buffer_len: 0,
            total: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(block[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h) = (
            state[0], state[1], state[2], state[3], state[4], state[5], state[6], state[7],
        );
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K256[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(value);
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total = self.total.wrapping_add(data.len() as u64);
        if self.buffer_len > 0 {
            let take = (64 - self.buffer_len).min(data.len());
            self.buffer[self.buffer_len..self.buffer_len + take].copy_from_slice(&data[..take]);
            self.buffer_len += take;
            data = &data[take..];
            if self.buffer_len == 64 {
                let block = self.buffer;
                Self::compress(&mut self.state, &block);
                self.buffer_len = 0;
            }
        }
        while data.len() >= 64 {
            let (block, rest) = data.split_at(64);
            Self::compress(&mut self.state, block.try_into().unwrap());
            data = rest;
        }
        if !data.is_empty() {
            self.buffer[..data.len()].copy_from_slice(data);
            self.buffer_len = data.len();
        }
    }

    fn finish(mut self) -> [u8; 32] {
        let bit_len = self.total.wrapping_mul(8);
        self.update(&[0x80]);
        while self.buffer_len != 56 {
            self.update(&[0]);
        }
        // update() counted the padding in total; restore bit length.
        let length = bit_len.to_be_bytes();
        self.update(&length);
        let mut digest = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            digest[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        digest
    }
}

fn stream_chunk(index: u64) -> Vec<u8> {
    let mut tile = [0u8; 256];
    for (k, byte) in tile.iter_mut().enumerate() {
        *byte = ((k as u64 * 167 + index * 31) & 0xff) as u8;
    }
    let mut chunk = Vec::with_capacity(64 * 1024);
    for _ in 0..256 {
        chunk.extend_from_slice(&tile);
    }
    chunk
}

#[test]
fn daemon_spawn_binary_round_trip_1gib_streaming() {
    {
        let mut h = Sha256::new();
        h.update(b"abc");
        let digest: String = h.finish().iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            digest, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            "sha256 impl sanity"
        );
    }
    let mut fx = SpawnFixture::new();
    let (in_read, mut in_write) = cloexec_pipe();
    let (mut out_read, out_write) = cloexec_pipe();
    let err_write = out_write.try_clone().unwrap();
    let fds = vec![
        OwnedFd::from(in_read),
        OwnedFd::from(out_write),
        OwnedFd::from(err_write),
    ];
    let started_reply = fx
        .start(11, vec![b"/bin/cat".to_vec()], "stdio", fds, json!({}))
        .unwrap();
    let Reply::Value(started) = started_reply else {
        panic!("worker.start must return a value");
    };
    let worker_id = started["worker_id"].as_str().unwrap().to_owned();
    let lease = started["lease_token"].as_str().unwrap().to_owned();
    let producer = thread::spawn(move || {
        let mut hasher = Sha256::new();
        for index in 0..16_384u64 {
            let chunk = stream_chunk(index);
            hasher.update(&chunk);
            in_write.write_all(&chunk).unwrap();
        }
        drop(in_write);
        hasher.finish()
    });
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buf = [0u8; 65536];
    loop {
        match out_read.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                hasher.update(&buf[..n]);
                total += n as u64;
                if total >= 1024 * 1024 * 1024 {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => panic!("read: {e}"),
        }
    }
    assert_eq!(total, 1024 * 1024 * 1024);
    assert_eq!(
        hasher.finish(),
        producer.join().unwrap(),
        "1 GiB hash mismatch"
    );
    let status = fx.wait_exited(&worker_id, &lease);
    assert_eq!(status["exit_code"], 0);
}

// --- exec3a: admission unification, queue semantics, identity ---

#[test]
fn queued_spawn_does_not_block_fitting_run_backfill() {
    // E2-R3 regression: one shared decide order — a queued
    // DaemonSpawn at the head that does not fit must not stall a
    // later small run that backfills; when capacity frees the
    // spawn promotes exactly once.
    let mut fx = SpawnFixture::new();
    fx.backend.0.lock().unwrap().available = Some(1400 * MB);
    let (in_read, mut in_write) = cloexec_pipe();
    let (out_read, out_write) = cloexec_pipe();
    let err_write = out_write.try_clone().unwrap();
    let fds = vec![
        OwnedFd::from(in_read),
        OwnedFd::from(out_write),
        OwnedFd::from(err_write),
    ];
    let started_reply = fx
        .start(7, vec![b"/bin/cat".to_vec()], "stdio", fds, json!({}))
        .unwrap();
    let Reply::Value(started) = started_reply else {
        panic!("spawn reply");
    };
    assert_eq!(started["state"], json!("queued"), "{started}");
    let worker_id = started["worker_id"].as_str().unwrap().to_owned();
    let lease = started["lease_token"].as_str().unwrap().to_owned();

    // Small run joins behind the spawn head and backfills.
    let mut agent = row(fx._dir.path());
    agent.state = AgentState::Queued;
    agent.ownership = None;
    agent.estimate = 64 * MIB;
    agent.uncapped_estimate = Some(64 * MIB);
    agent.memory_max = 64 * MIB;
    fx.engine.put(agent.clone(), None).unwrap();
    fx.engine.enqueue(&agent).unwrap();
    fx.engine.tick().unwrap();
    fx.engine.await_work();
    assert_eq!(
        fx.engine.get(&agent.id).unwrap().state,
        AgentState::Running,
        "fitting run must backfill past the queued spawn"
    );
    assert_eq!(fx.backend.0.lock().unwrap().started, 1);
    assert!(
        fx.engine.spawns[&worker_id].pending.is_some(),
        "spawn still queued behind its reserve"
    );

    // Capacity frees: spawn promotes exactly once and works.
    fx.backend.0.lock().unwrap().available = Some(7000 * MB);
    fx.engine.reconcile_spawns();
    let worker = fx.engine.spawns.get(&worker_id).expect("spawn tracked");
    assert!(
        worker.pending.is_none(),
        "spawn promoted after capacity freed"
    );
    assert_ne!(worker.supervisor_pid, 0);
    in_write.write_all(b"after-backfill").unwrap();
    let got = read_exact_deadline(&out_read, b"after-backfill".len(), Duration::from_secs(10));
    assert_eq!(got, b"after-backfill");
    drop(in_write);
    let status = fx.wait_exited(&worker_id, &lease);
    assert_eq!(status["exit_code"], json!(0));
}

#[test]
fn daemon_spawn_memory_max_property_and_readback() {
    // D3: with memory_max_mb configured, the supervisor scope must
    // be created with the MemoryMax property and the daemon must
    // read it back before GO. The PATH shim does not apply
    // properties, so read-back must fail closed (Err, no GO).
    let mut fx = SpawnFixture::new();
    std::fs::write(
        &fx.paths().config,
        "[agents.codex]\ncmd=\"cat\"\nmemory_reserve_mb=256\nmemory_max_mb=768\n",
    )
    .unwrap();
    let log = fx._dir.path().join("systemd-run.log");
    std::env::set_var("FAKE_SYSTEMD_RUN_LOG", &log);
    let (in_read, _in_write) = cloexec_pipe();
    let (out_read, out_write) = cloexec_pipe();
    let err_write = out_write.try_clone().unwrap();
    let reply = fx.start(
        7,
        vec![b"/bin/cat".to_vec()],
        "stdio",
        vec![
            OwnedFd::from(in_read),
            OwnedFd::from(out_write),
            OwnedFd::from(err_write),
        ],
        json!({}),
    );
    std::env::remove_var("FAKE_SYSTEMD_RUN_LOG");
    let logged = std::fs::read_to_string(&log).unwrap_or_default();
    let err = reply.expect_err("read-back mismatch under the shim must refuse launch");
    assert!(
        err.message.contains("limits not applied"),
        "unexpected error: {err:?} log={logged}"
    );
    assert!(
        logged.contains("--property=MemoryMax=805306368"),
        "{logged}"
    );
    assert!(
        !logged.contains("--property=MemoryHigh="),
        "run-path parity: memory.high stays at max: {logged}"
    );
    drop(out_read);
}

#[test]
#[ignore = "real-cgroup: allocates past memory_max_mb under a real vvtest-* slice; run --ignored under memgate inside a vvtest scope"]
fn daemon_spawn_memory_limit_enforced_real_cgroup() {
    let _lock = SPAWN_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    let slice_name = format!("vvtest-d123-{}.slice", std::process::id());
    let created = Command::new("busctl")
        .args([
            "--user",
            "call",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "StartTransientUnit",
            "ssa(sv)a(sa(sv))",
            &slice_name,
            "fail",
            "2",
            "MemoryMax",
            "t",
            "1073741824",
            "MemorySwapMax",
            "t",
            "0",
            "0",
        ])
        .status()
        .unwrap();
    assert!(created.success(), "create transient slice {slice_name}");
    struct SliceCleanup(String);
    impl Drop for SliceCleanup {
        fn drop(&mut self) {
            let _ = Command::new("systemctl")
                .args(["--user", "stop", &self.0])
                .status();
        }
    }
    let _cleanup = SliceCleanup(slice_name.clone());
    std::fs::write(
        &paths.config,
        format!(
            "slice = \"{slice_name}\"\n[agents.codex]\ncmd=\"cat\"\nmemory_reserve_mb=32\nmemory_max_mb=64\n"
        ),
    )
    .unwrap();
    let supervisor = dir.path().join("fake-supervisor.py");
    std::fs::write(&supervisor, FAKE_SUPERVISOR_PY).unwrap();
    std::fs::set_permissions(&supervisor, std::fs::Permissions::from_mode(0o755)).unwrap();
    let backend = FakePlatform::default();
    backend.0.lock().unwrap().supervisor_program = Some(supervisor);
    let mut engine = Engine::new(backend, paths).unwrap();
    let (in_read, _in_write) = cloexec_pipe();
    let (out_read, out_write) = cloexec_pipe();
    let err_write = out_write.try_clone().unwrap();
    let alloc_script =
        "blob = bytearray(256 * 1024 * 1024)\nfor i in range(0, len(blob), 4096):\n    blob[i] = 1\nimport time; time.sleep(30)\n";
    let params = json!({
        "agent": "codex",
        "worktree": dir.path(),
        "pid": std::process::id(),
        "argv_hex": hex_of(&[b"/usr/bin/python3".to_vec(), b"-c".to_vec(), alloc_script.as_bytes().to_vec()]),
        "io_mode": "stdio",
        "idempotency_key": "spawn-realmax-key",
        "rows": 24,
        "cols": 80,
    });
    let reply = engine
        .handle_with_fds(
            7,
            "worker.start",
            params,
            vec![
                OwnedFd::from(in_read),
                OwnedFd::from(out_write),
                OwnedFd::from(err_write),
            ],
            None,
        )
        .expect("spawn with 64MiB max must start (alloc happens after GO)");
    let Reply::Value(started) = reply else {
        panic!("expected value reply");
    };
    let worker_id = started["worker_id"].as_str().unwrap().to_owned();
    let lease = started["lease_token"].as_str().unwrap().to_owned();
    let agent_id = started["agent_id"].as_str().unwrap().to_owned();
    let fields = engine
        .store
        .ownership_fields(&AgentId(agent_id))
        .unwrap()
        .unwrap();
    let group = vivarium_sys::cgroup::absolute(fields.cgroup.as_deref().unwrap_or_default())
        .expect("spawn scope cgroup path");
    let kernel_max = std::fs::read_to_string(group.join("memory.max"))
        .unwrap()
        .trim()
        .to_owned();
    assert_eq!(kernel_max, "67108864", "kernel enforced the configured max");
    // The 256 MiB allocation must be OOM-killed inside the scope.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let mut exited = None;
    while std::time::Instant::now() < deadline {
        engine.reconcile_spawns();
        if let Ok(Reply::Value(status)) = engine.handle(
            0,
            "worker.status",
            json!({"worker_id": worker_id, "lease": lease}),
        ) {
            if status["state"].as_str() == Some("exited") {
                exited = Some(status);
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let status = exited.expect("worker must exit under the memory limit");
    assert_eq!(status["signal"], json!(9), "OOM SIGKILL expected: {status}");
    drop(out_read);
}

#[test]
fn daemon_spawn_stop_by_agent_id_ends_workload() {
    // D1: spawn ids are not in the agents map; stop must route to
    // the recovered/live worker and end the workload (pre-fix:
    // "agent not found").
    let mut fx = SpawnFixture::new();
    let (in_read, _in_write) = cloexec_pipe();
    let (out_read, out_write) = cloexec_pipe();
    let err_write = out_write.try_clone().unwrap();
    let reply = fx
        .start(
            7,
            vec![b"/bin/cat".to_vec()],
            "stdio",
            vec![
                OwnedFd::from(in_read),
                OwnedFd::from(out_write),
                OwnedFd::from(err_write),
            ],
            json!({}),
        )
        .unwrap();
    let Reply::Value(started) = reply else {
        panic!("expected value reply");
    };
    let worker_id = started["worker_id"].as_str().unwrap().to_owned();
    let lease = started["lease_token"].as_str().unwrap().to_owned();
    let agent_id = started["agent_id"].as_str().unwrap().to_owned();
    let stopped = request(&mut fx.engine, "stop", json!({"id": agent_id}))
        .expect("stop by spawn agent id must succeed");
    assert!(matches!(stopped, Reply::Value(_)), "{stopped:?}");
    let status = fx.wait_exited(&worker_id, &lease);
    assert_eq!(
        status["signal"],
        json!(15),
        "SIGTERM via begin_stop: {status}"
    );
    drop(out_read);
}

#[test]
fn d5_engine_new_starts_with_persisted_queued_spawn_row() {
    use crate::store::NewReservation;
    let mut fx = SpawnFixture::new();
    let now = chrono::Utc::now().timestamp();
    fx.engine
        .store
        .create_reservation(
            NewReservation {
                id: Some("spawn-d5queued".into()),
                reserved_bytes: 268_435_456,
                ttl_s: None,
                lease_token_hash: None,
                idempotency_key: None,
                params_hash: None,
            },
            now,
        )
        .unwrap();
    let paths = fx.paths();
    let backend = fx.backend.clone();
    fx.engine =
        Engine::new(backend, paths).expect("daemon must start with a persisted queued spawn row");
    let record = fx
        .engine
        .store
        .reservation("spawn-d5queued")
        .unwrap()
        .expect("row exists");
    assert!(
        record.state.is_terminal(),
        "queued spawn row must end terminal, got {:?}",
        record.state
    );
}

#[test]
fn d5_queued_spawn_client_disconnect_ends_terminal_and_restart_succeeds() {
    let mut fx = SpawnFixture::new();
    fx.backend.0.lock().unwrap().available = Some(300 * MIB);
    let (in_read, in_write) = cloexec_pipe();
    let (out_read, out_write) = cloexec_pipe();
    let err_write = out_write.try_clone().unwrap();
    let fds = vec![
        OwnedFd::from(in_read),
        OwnedFd::from(out_write),
        OwnedFd::from(err_write),
    ];
    let started = fx
        .start(7, vec![b"/bin/cat".to_vec()], "stdio", fds, json!({}))
        .unwrap();
    let Reply::Value(started) = started else {
        panic!("worker.start must return a value");
    };
    let worker_id = started["worker_id"].as_str().unwrap().to_owned();
    assert_eq!(started["state"], json!("queued"), "must queue: {started}");
    fx.engine.spawn_detached(7);
    let record = fx
        .engine
        .store
        .reservation(&worker_id)
        .unwrap()
        .expect("row exists");
    assert!(
        record.state.is_terminal(),
        "disconnected queued spawn must end terminal, got {:?}",
        record.state
    );
    let paths = fx.paths();
    let backend = fx.backend.clone();
    fx.engine =
        Engine::new(backend, paths).expect("restart succeeds after queued-spawn disconnect");
    let record = fx
        .engine
        .store
        .reservation(&worker_id)
        .unwrap()
        .expect("row exists");
    assert!(record.state.is_terminal());
    drop(in_write);
    drop(out_read);
}

#[test]
fn d6_stale_client_disconnect_does_not_detach_reattached_worker() {
    let mut fx = SpawnFixture::new();
    let script = fx._dir.path().join("tty-echo.py");
    std::fs::write(&script, TTY_ECHO_PY).unwrap();
    let reply = fx
        .start(
            7,
            vec![
                b"/usr/bin/python3".to_vec(),
                b"-I".to_vec(),
                script.as_os_str().as_encoded_bytes().to_vec(),
            ],
            "pty",
            Vec::new(),
            json!({"pty_hold_s": 60}),
        )
        .unwrap();
    let (started, master_fds) = match reply {
        Reply::ValueWithFds(value, fds) => (value, fds),
        _ => panic!("expected pty master fd reply"),
    };
    let worker_id = started["worker_id"].as_str().unwrap().to_owned();
    let lease = started["lease_token"].as_str().unwrap().to_owned();
    let _master = StdFile::from(master_fds.into_iter().next().unwrap());
    // Reattach on a second client; the first client's entry is stale.
    fx.engine
        .handle_with_fds(
            9,
            "worker.attach_client",
            json!({"worker_id": worker_id, "lease": lease}),
            Vec::new(),
            None,
        )
        .unwrap();
    // Mirrors Session::reconnect (cli run_cmd.rs): the new client
    // attaches first, then the old Client is dropped, which the
    // daemon observes as spawn_detached(old). The superseded
    // client's attachment entry must already be gone.
    assert!(
        !fx.engine.spawn_attachments.contains_key(&7),
        "attach must drop the superseded client's attachment entry"
    );
    // Disconnecting the superseded client must not detach the worker
    // or start the PTY hold timer.
    fx.engine.spawn_detached(7);
    let worker = fx.engine.spawns.get(&worker_id).expect("worker tracked");
    assert_eq!(
        worker.attached,
        Some(9),
        "worker must stay attached to the new client"
    );
    assert!(
        worker.detached_at.is_none(),
        "PTY hold timer must not start on stale disconnect"
    );
    // Disconnecting the current client starts the hold.
    fx.engine.spawn_detached(9);
    let worker = fx.engine.spawns.get(&worker_id).expect("worker tracked");
    assert_eq!(worker.attached, None);
    assert!(
        worker.detached_at.is_some(),
        "PTY hold must start when the attached client disconnects"
    );
}

#[test]
fn d5_sweep_terminalizes_stale_orphan_queued_spawn_row() {
    use crate::store::NewReservation;
    let mut fx = SpawnFixture::new();
    fx.engine
        .store
        .create_reservation(
            NewReservation {
                id: Some("spawn-d5sweep".into()),
                reserved_bytes: 268_435_456,
                ttl_s: None,
                lease_token_hash: None,
                idempotency_key: None,
                params_hash: None,
            },
            1000,
        )
        .unwrap();
    // No live worker is tracked for the row and it is long stale:
    // one sweep must terminalize it (Cancel -> Released).
    fx.engine.reconcile_execs();
    let record = fx
        .engine
        .store
        .reservation("spawn-d5sweep")
        .unwrap()
        .expect("row exists");
    assert!(
        record.state.is_terminal(),
        "sweep must terminalize stale orphan queued spawn, got {:?}",
        record.state
    );
    fx.engine = Engine::new(fx.backend.clone(), fx.paths()).expect("restart succeeds after sweep");
}

#[test]
fn d9_reject_policy_rejected_spawn_never_launches() {
    let mut fx = SpawnFixture::new_with_config(
        "[agents.codex]\ncmd=\"cat\"\nmemory_reserve_mb=256\n[admission]\non_capacity_lost=\"reject\"\n",
    );
    fx.backend.0.lock().unwrap().available = Some(300 * MIB);
    let (in_read, _in_write) = cloexec_pipe();
    let (out_read, out_write) = cloexec_pipe();
    let err_write = out_write.try_clone().unwrap();
    let fds = vec![
        OwnedFd::from(in_read),
        OwnedFd::from(out_write),
        OwnedFd::from(err_write),
    ];
    let started = fx
        .start(7, vec![b"/bin/cat".to_vec()], "stdio", fds, json!({}))
        .unwrap();
    let Reply::Value(started) = started else {
        panic!("worker.start must return a value");
    };
    let worker_id = started["worker_id"].as_str().unwrap().to_owned();
    let lease = started["lease_token"].as_str().unwrap().to_owned();
    assert_eq!(started["state"], json!("queued"), "must queue: {started}");
    // Capacity shrinks below the reserve: a binding cgroup limit
    // under the 256 MiB reserve makes decide() reject the ticket.
    fx.backend.0.lock().unwrap().cgroup_limit = Some(empty_cgroup(200 * MB));
    fx.engine.reconcile_spawns();
    fx.engine.reconcile_spawns();
    assert!(
        !fx.engine.spawns.contains_key(&worker_id),
        "rejected spawn must not launch or stay tracked (supervisor_pid={:?})",
        fx.engine
            .spawns
            .get(&worker_id)
            .map(|worker| worker.supervisor_pid)
    );
    let record = fx
        .engine
        .store
        .reservation(&worker_id)
        .unwrap()
        .expect("row exists");
    assert!(
        record.state.is_terminal(),
        "rejected spawn reservation must end terminal, got {:?}",
        record.state
    );
    // A waiting client polling worker.status gets the capacity
    // refusal (same code/message family as a direct run refusal),
    // not "unknown worker" polling forever.
    let err = fx
        .engine
        .handle(
            0,
            "worker.status",
            json!({"worker_id": worker_id, "lease": lease}),
        )
        .unwrap_err();
    assert_eq!(
        err.code,
        vivarium_core::runtime_model::RpcErrorCode::Capacity.code(),
        "{err:?}"
    );
    assert!(
        err.message.starts_with("capacity: Reservation of"),
        "{}",
        err.message
    );
    drop(out_read);
}

#[test]
fn d9_wait_policy_spawn_stays_queued() {
    let mut fx = SpawnFixture::new();
    fx.backend.0.lock().unwrap().available = Some(300 * MIB);
    let (in_read, _in_write) = cloexec_pipe();
    let (out_read, out_write) = cloexec_pipe();
    let err_write = out_write.try_clone().unwrap();
    let fds = vec![
        OwnedFd::from(in_read),
        OwnedFd::from(out_write),
        OwnedFd::from(err_write),
    ];
    let started = fx
        .start(7, vec![b"/bin/cat".to_vec()], "stdio", fds, json!({}))
        .unwrap();
    let Reply::Value(started) = started else {
        panic!("worker.start must return a value");
    };
    let worker_id = started["worker_id"].as_str().unwrap().to_owned();
    assert_eq!(started["state"], json!("queued"), "must queue: {started}");
    fx.engine.reconcile_spawns();
    fx.engine.reconcile_spawns();
    let worker = fx
        .engine
        .spawns
        .get(&worker_id)
        .expect("wait-policy spawn stays tracked");
    assert!(
        worker.pending.is_some(),
        "wait-policy spawn must stay pending"
    );
    assert_eq!(
        worker.supervisor_pid, 0,
        "wait-policy spawn must not launch"
    );
    let record = fx
        .engine
        .store
        .reservation(&worker_id)
        .unwrap()
        .expect("row exists");
    assert!(
        !record.state.is_terminal(),
        "wait-policy reservation must stay queued, got {:?}",
        record.state
    );
    drop(out_read);
}
