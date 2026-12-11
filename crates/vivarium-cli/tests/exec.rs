//! `vivarium exec` end-to-end slice tests (Standalone × InPlaceExec).
//!
//! The daemon is a fake Unix-socket JSON-RPC server and `systemd-run`
//! is a PATH shim that mimics `--scope` by exec'ing the command in
//! place (collapsing the wrapper's `$$` escaping, applying
//! `--setenv`, resetting signals). Real systemd/cgroup placement is
//! NOT exercised here: production scope placement uses the shared
//! `vivarium.slice`, which isolated tests must never touch (see the
//! BLOCKED note in the task report). One smoke test uses the real
//! daemon binary with private XDG dirs for the deterministic
//! windows-binary refusal.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tempfile::{tempdir, TempDir};

const NONCE: &str = "abababababababababababababababababababababababababababababababab";
const AGENT_ID: &str = "a1b2c3d4e5f6";

#[derive(Clone, Copy, Debug, PartialEq)]
enum FakeMode {
    Admit,
    PlacementRefused,
    CapacityRefused,
    QueuedThenTerminal,
    BusyThenQueuedAdmit,
    QueuedOverloadThenAdmit,
}

struct FakeDaemon {
    requests: Arc<Mutex<Vec<Value>>>,
    mode: Arc<Mutex<FakeMode>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
    socket: PathBuf,
}

impl FakeDaemon {
    fn start(runtime: &Path) -> Self {
        let socket = runtime.join("vivarium.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let mode = Arc::new(Mutex::new(FakeMode::Admit));
        let stop = Arc::new(AtomicBool::new(false));
        let (req, md, st) = (requests.clone(), mode.clone(), stop.clone());
        let handle = thread::spawn(move || {
            while !st.load(Ordering::Relaxed) {
                let Ok((stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let (req, md) = (req.clone(), md.clone());
                thread::spawn(move || serve_one(stream, req, md));
            }
        });
        Self {
            requests,
            mode,
            stop,
            handle: Some(handle),
            socket,
        }
    }

    fn set_mode(&self, mode: FakeMode) {
        *self.mode.lock().unwrap() = mode;
    }
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = UnixStream::connect(&self.socket);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn serve_one(mut stream: UnixStream, requests: Arc<Mutex<Vec<Value>>>, mode: Arc<Mutex<FakeMode>>) {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let request: Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(_) => return,
        };
        let prepare_count = {
            let mut reqs = requests.lock().unwrap();
            reqs.push(request.clone());
            reqs.iter()
                .filter(|r| r["method"] == "exec.prepare")
                .count()
        };
        let id = request["id"].clone();
        let response = match *mode.lock().unwrap() {
            FakeMode::QueuedThenTerminal if prepare_count > 1 => json!({
                "jsonrpc": "2.0", "id": id,
                "error": {"code": -32000,
                          "message": "exec reservation already failed"}
            }),
            FakeMode::QueuedThenTerminal => json!({
                "jsonrpc": "2.0", "id": id,
                "result": {
                    "state": "queued",
                    "lease_token": "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcd",
                }
            }),
            FakeMode::BusyThenQueuedAdmit if prepare_count == 1 => json!({
                "jsonrpc": "2.0", "id": id,
                "error": {"code": -32001,
                          "message": "vivarium daemon is busy, retry"}
            }),
            FakeMode::BusyThenQueuedAdmit if prepare_count == 2 => json!({
                "jsonrpc": "2.0", "id": id,
                "result": {
                    "state": "queued",
                    "lease_token": "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcd",
                }
            }),
            FakeMode::QueuedOverloadThenAdmit if prepare_count == 1 => json!({
                "jsonrpc": "2.0", "id": id,
                "result": {
                    "state": "queued",
                    "lease_token": "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcd",
                }
            }),
            FakeMode::QueuedOverloadThenAdmit if prepare_count == 2 => json!({
                "jsonrpc": "2.0", "id": id,
                "error": {"code": -32000,
                          "message": "vivarium daemon connection capacity reached"}
            }),
            FakeMode::BusyThenQueuedAdmit | FakeMode::QueuedOverloadThenAdmit => json!({
                "jsonrpc": "2.0", "id": id,
                "result": {
                    "agent_id": AGENT_ID,
                    "reservation_id": format!("exec-{AGENT_ID}"),
                    "generation": 3,
                    "reserved_bytes": 268435456,
                    "owner_nonce": NONCE,
                    "lease_token": "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcd",
                    "unit": format!("agent-{AGENT_ID}.scope"),
                    "slice": "vivarium.slice",
                    "cgroup": format!("/user.slice/user-1000.slice/vivarium.slice/agent-{AGENT_ID}.scope"),
                    "adapter": "generic",
                    "io_mode": request["params"]["io_mode"],
                    "placement": "standalone",
                    "launch": "in_place_exec",
                }
            }),
            FakeMode::Admit => json!({
                "jsonrpc": "2.0", "id": id,
                "result": {
                    "agent_id": AGENT_ID,
                    "reservation_id": format!("exec-{AGENT_ID}"),
                    "generation": 3,
                    "reserved_bytes": 268435456,
                    "owner_nonce": NONCE,
                    "lease_token": "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcd",
                    "unit": format!("agent-{AGENT_ID}.scope"),
                    "slice": "vivarium.slice",
                    "cgroup": format!("/user.slice/user-1000.slice/vivarium.slice/agent-{AGENT_ID}.scope"),
                    "adapter": "generic",
                    "io_mode": request["params"]["io_mode"],
                    "placement": "standalone",
                    "launch": "in_place_exec",
                }
            }),
            FakeMode::PlacementRefused => json!({
                "jsonrpc": "2.0", "id": id,
                "error": {"code": -32015,
                          "message": "parent_limit_escape: the caller sits under a finite ancestor limit; run through the harness nested placement instead"}
            }),
            FakeMode::CapacityRefused => json!({
                "jsonrpc": "2.0", "id": id,
                "error": {"code": -32013,
                          "message": "capacity: Reservation of 99999.00 MiB exceeds admission capacity of 1024.00 MiB."}
            }),
        };
        let mut bytes = serde_json::to_vec(&response).unwrap();
        bytes.push(b'\n');
        if stream.write_all(&bytes).is_err() {
            return;
        }
    }
}

const SHIM: &str = r#"#!/usr/bin/python3
import json, os, signal, sys
for sig in range(1, 32):
    try:
        signal.signal(sig, signal.SIG_DFL)
    except Exception:
        pass
args = sys.argv[1:]
sep = args.index("--")
opts, cmd = args[:sep], args[sep + 1:]
env = dict(os.environ)
unit = None
i = 0
while i < len(opts):
    a = opts[i]
    if a.startswith("--setenv="):
        k, v = a[9:].split("=", 1)
        env[k] = v
    elif a == "--unit":
        unit = opts[i + 1]
        i += 1
    elif a.startswith("--unit="):
        unit = a[7:]
    i += 1
cmd = [c.replace("$$", "$") for c in cmd]
log = os.environ.get("FAKE_SYSTEMD_RUN_LOG")
if log:
    with open(log, "a") as fh:
        fh.write(json.dumps({"argv": args, "unit": unit, "cmd": cmd}) + "\n")
os.execvpe(cmd[0], cmd, env)
"#;

const REPORT: &str = r#"import os, sys
print(f"pid={os.getpid()}")
print(f"nonce={os.environ.get('VIVARIUM_OWNER_NONCE')}")
print(f"agent={os.environ.get('VIVARIUM_AGENT_ID')}")
print("tty=" + "".join("T" if os.isatty(fd) else "F" for fd in (0, 1, 2)))
try:
    print("ttyname=" + os.ttyname(0))
except Exception:
    print("ttyname=none")
sys.stdout.flush()
"#;

const ARGS: &str = r#"import os, sys
for a in sys.argv[1:]:
    b = os.fsencode(a)
    print(f"{len(b)}:{b.hex()}")
sys.stdout.flush()
"#;

const TOUCH: &str = r#"import sys
open(sys.argv[1], "w").write("ran")
"#;

const PTYRUN: &str = r#"import fcntl, os, pty, select, subprocess, sys, termios, time
master, slave = pty.openpty()
slave_name = os.ttyname(slave)
def preexec():
    os.setsid()
    fd = os.open(slave_name, os.O_RDWR)
    fcntl.ioctl(fd, termios.TIOCSCTTY, 0)
    os.close(fd)
proc = subprocess.Popen(sys.argv[1:], stdin=slave, stdout=slave, stderr=slave,
                        preexec_fn=preexec, env=dict(os.environ))
os.close(slave)
out = b""
deadline = time.time() + 15
while time.time() < deadline:
    if proc.poll() is not None:
        r, _, _ = select.select([master], [], [], 0.2)
        if not r:
            break
    r, _, _ = select.select([master], [], [], 0.2)
    if r:
        try:
            data = os.read(master, 4096)
        except OSError:
            break
        if not data:
            break
        out += data
if proc.poll() is None:
    proc.kill()
rc = proc.wait()
sys.stdout.buffer.write(out)
sys.stdout.buffer.write(f"\nHARNESS_RC={rc}\n".encode())
sys.stdout.flush()
"#;

struct Fixture {
    _root: TempDir,
    runtime: PathBuf,
    config: PathBuf,
    state: PathBuf,
    worktree: PathBuf,
    shim_bin: PathBuf,
    log: PathBuf,
    report: PathBuf,
    args_py: PathBuf,
    touch_py: PathBuf,
    ptyrun: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempdir().unwrap();
        let base = root.path();
        for dir in ["runtime", "config", "state", "work", "bin"] {
            fs::create_dir_all(base.join(dir)).unwrap();
        }
        // Paths::prepare requires 0700 private dirs for state/runtime.
        for dir in ["runtime", "state", "config"] {
            fs::set_permissions(base.join(dir), fs::Permissions::from_mode(0o700)).unwrap();
        }
        let write = |name: &str, text: &str, executable: bool| {
            let path = base.join(name);
            fs::write(&path, text).unwrap();
            if executable {
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            }
            path
        };
        let shim_bin = base.join("bin");
        write("bin/systemd-run", SHIM, true);
        Self {
            report: write("report.py", REPORT, false),
            args_py: write("args.py", ARGS, false),
            touch_py: write("touch.py", TOUCH, false),
            ptyrun: write("ptyrun.py", PTYRUN, false),
            log: base.join("systemd-run.log"),
            runtime: base.join("runtime"),
            config: base.join("config"),
            state: base.join("state"),
            worktree: base.join("work"),
            shim_bin,
            _root: root,
        }
    }

    fn apply_env(&self, cmd: &mut Command) {
        let path = format!(
            "{}:{}",
            self.shim_bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        cmd.env("XDG_RUNTIME_DIR", &self.runtime)
            .env("XDG_CONFIG_HOME", &self.config)
            .env("XDG_STATE_HOME", &self.state)
            .env("PATH", path)
            .env("FAKE_SYSTEMD_RUN_LOG", &self.log)
            .current_dir(&self.worktree);
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_vivarium"));
        self.apply_env(&mut cmd);
        cmd
    }

    /// Executable copy of a helper script (for `[prog, --version]` probe
    /// argv, where the version flag must be the only argument).
    fn executable_helper(&self, name: &str, body: &str) -> PathBuf {
        let path = self.worktree.join(name);
        fs::write(&path, format!("#!/usr/bin/python3\n{body}")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn exec(&self, command: &[std::ffi::OsString]) -> Command {
        let mut cmd = self.command();
        cmd.arg("exec")
            .args(["--agent", "exec-test", "--worktree"])
            .arg(&self.worktree)
            .arg("--")
            .args(command.iter().map(|arg| arg.as_os_str()));
        cmd
    }

    fn shim_log(&self) -> Vec<Value> {
        let Ok(text) = fs::read_to_string(&self.log) else {
            return Vec::new();
        };
        text.lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }
}

fn os(text: &str) -> std::ffi::OsString {
    text.into()
}

#[test]
fn probe_bypasses_daemon_and_keeps_pid() {
    let fx = Fixture::new();
    // No daemon socket at all; probe argv must not need one.
    let report = fx.executable_helper("report-x", REPORT);
    let child = fx
        .exec(&[report.into(), os("--version")])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.starts_with(&format!("pid={pid}\n")), "{stdout}");
}

#[test]
fn daemon_absent_exits_75_without_running() {
    let fx = Fixture::new();
    let marker = fx.worktree.join("ran");
    let output = fx
        .exec(&[
            os("/usr/bin/python3"),
            os("-I"),
            fx.touch_py.clone().into(),
            marker.clone().into(),
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(75));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "vivarium: daemon unavailable\n"
    );
    assert!(!marker.exists(), "workload must not run without admission");
}

#[test]
fn refusals_exit_78_with_frozen_code() {
    let fx = Fixture::new();
    let daemon = FakeDaemon::start(&fx.runtime);
    for (mode, code) in [
        (FakeMode::PlacementRefused, "parent_limit_escape"),
        (FakeMode::CapacityRefused, "capacity"),
    ] {
        daemon.set_mode(mode);
        let marker = fx.worktree.join("ran");
        let output = fx
            .exec(&[
                os("/usr/bin/python3"),
                os("-I"),
                fx.touch_py.clone().into(),
                marker.clone().into(),
            ])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(78), "{mode:?}");
        assert!(output.stdout.is_empty(), "wrapper wrote to stdout");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(stderr.lines().count(), 1, "{stderr}");
        assert!(
            stderr.starts_with(&format!("vivarium: refused: {code}:")),
            "{stderr}"
        );
        assert!(!marker.exists(), "refused workload must not run");
    }
}

#[test]
fn admitted_same_pid_stdout_exact_and_scope_argv() {
    let fx = Fixture::new();
    let daemon = FakeDaemon::start(&fx.runtime);
    let child = fx
        .exec(&[os("/usr/bin/python3"), os("-I"), fx.report.clone().into()])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        stdout,
        format!("pid={pid}\nnonce={NONCE}\nagent={AGENT_ID}\ntty=FFF\nttyname=none\n"),
        "wrapper must write nothing to stdout"
    );
    let requests = daemon.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["method"], "exec.prepare");
    assert_eq!(requests[0]["params"]["pid"], pid);
    assert_eq!(requests[0]["params"]["agent"], "exec-test");
    drop(requests);
    let log = fx.shim_log();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0]["unit"], format!("agent-{AGENT_ID}.scope"));
    let argv: Vec<String> = log[0]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap().to_string())
        .collect();
    for expected in ["--user", "--scope", "--collect", "--slice=vivarium.slice"] {
        assert!(argv.iter().any(|arg| arg == expected), "{argv:?}");
    }
    assert!(argv
        .iter()
        .any(|arg| arg == &format!("--setenv=VIVARIUM_OWNER_NONCE={NONCE}")));
}

#[test]
fn admitted_argv_boundaries_round_trip() {
    use std::os::unix::ffi::OsStringExt;
    let fx = Fixture::new();
    let _daemon = FakeDaemon::start(&fx.runtime);
    let args: Vec<std::ffi::OsString> = vec![
        "".into(),
        "with space".into(),
        "line\nbreak".into(),
        "tab\there".into(),
        "-n".into(),
        "--leading-dashes".into(),
        "$HOME".into(),
        "$$double".into(),
        "trailing ".into(),
        std::ffi::OsString::from_vec(vec![0xff, 0xfe, 0x80, b'$']),
    ];
    let mut command: Vec<std::ffi::OsString> =
        vec![os("/usr/bin/python3"), os("-I"), fx.args_py.clone().into()];
    let expected: Vec<String> = args
        .iter()
        .map(|arg| {
            let bytes = arg.as_encoded_bytes();
            format!(
                "{}:{}",
                bytes.len(),
                bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
            )
        })
        .collect();
    command.extend(args);
    let output = fx.exec(&command).output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout.lines().collect::<Vec<_>>(), expected);
}

#[test]
fn admitted_exit_codes_0_to_255() {
    let fx = Fixture::new();
    let _daemon = FakeDaemon::start(&fx.runtime);
    for code in 0..=255u32 {
        let output = fx
            .exec(&[
                os("/bin/sh"),
                os("-c"),
                os("exit $1"),
                os("sh"),
                os(&code.to_string()),
            ])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(code as i32), "exit {code}");
        assert!(output.stdout.is_empty(), "exit {code} wrote to stdout");
    }
}

#[test]
fn admitted_signals_reproduce() {
    let fx = Fixture::new();
    let _daemon = FakeDaemon::start(&fx.runtime);
    for (name, number) in [
        ("HUP", libc::SIGHUP),
        ("INT", libc::SIGINT),
        ("QUIT", libc::SIGQUIT),
        ("ILL", libc::SIGILL),
        ("TRAP", libc::SIGTRAP),
        ("ABRT", libc::SIGABRT),
        ("BUS", libc::SIGBUS),
        ("FPE", libc::SIGFPE),
        ("KILL", libc::SIGKILL),
        ("USR1", libc::SIGUSR1),
        ("SEGV", libc::SIGSEGV),
        ("USR2", libc::SIGUSR2),
        ("PIPE", libc::SIGPIPE),
        ("TERM", libc::SIGTERM),
    ] {
        let output = fx
            .exec(&[os("/bin/sh"), os("-c"), os(&format!("kill -{name} $$"))])
            .output()
            .unwrap();
        assert_eq!(
            output.status.signal(),
            Some(number),
            "signal {name} status={:?}",
            output.status
        );
    }
}

#[test]
fn inherited_sigign_is_reset_before_direct_exec() {
    let fx = Fixture::new();
    // /bin/sh does not touch SIGPIPE (python would re-ignore it), so
    // its SigIgn mask shows exactly what the wrapper handed over.
    let sigreport = fx.worktree.join("sigreport-x");
    fs::write(&sigreport, "#!/bin/sh\ngrep '^SigIgn:' /proc/self/status\n").unwrap();
    fs::set_permissions(&sigreport, fs::Permissions::from_mode(0o755)).unwrap();
    let mut command = fx.exec(&[sigreport.into(), os("--version")]);
    // Ignore SIGUSR1 in the child before it execs vivarium; the
    // wrapper must reset it to default before exec'ing the workload.
    unsafe {
        command.pre_exec(|| {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = libc::SIG_IGN;
            libc::sigemptyset(&mut action.sa_mask);
            if libc::sigaction(libc::SIGUSR1, &action, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let output = command.output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8(output.stdout).unwrap();
    let mask = u64::from_str_radix(
        stdout
            .trim()
            .strip_prefix("SigIgn:")
            .expect("SigIgn line")
            .trim(),
        16,
    )
    .unwrap();
    assert_eq!(
        mask & (1u64 << (libc::SIGPIPE - 1)),
        0,
        "SIGPIPE must be SIG_DFL"
    );
    assert_eq!(
        mask & (1u64 << (libc::SIGUSR1 - 1)),
        0,
        "SIGUSR1 must be SIG_DFL"
    );
}

#[test]
fn admitted_tty_and_controlling_terminal_inherited() {
    let fx = Fixture::new();
    let _daemon = FakeDaemon::start(&fx.runtime);
    let mut harness = Command::new("/usr/bin/python3");
    fx.apply_env(&mut harness);
    harness.args(["-I", fx.ptyrun.to_str().unwrap()]);
    // The harness spawns vivarium itself; rebuild the exec argv there.
    let vivarium = env!("CARGO_BIN_EXE_vivarium");
    for arg in [
        vivarium,
        "exec",
        "--agent",
        "exec-test",
        "--worktree",
        fx.worktree.to_str().unwrap(),
        "--",
        "/usr/bin/python3",
        "-I",
        fx.report.to_str().unwrap(),
    ] {
        harness.arg(arg);
    }
    let output = harness.output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout).replace('\r', "");
    assert!(stdout.contains("tty=TTT"), "{stdout}");
    assert!(stdout.contains("ttyname=/dev/pts/"), "{stdout}");
    assert!(stdout.contains("HARNESS_RC=0"), "{stdout}");
}

// --- streaming SHA-256 (test-only, FIPS 180-4) ---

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

#[test]
fn sha256_known_vectors() {
    let hex = |data: &[u8]| {
        let mut hasher = Sha256::new();
        hasher.update(data);
        hasher
            .finish()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    assert_eq!(
        hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
}

/// Deterministic chunk: a rotated permutation tile repeated, so every
/// chunk covers all 256 byte values without per-byte generation.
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
fn admitted_binary_round_trip_1gib_streaming() {
    let fx = Fixture::new();
    let _daemon = FakeDaemon::start(&fx.runtime);
    let mut child: Child = fx
        .exec(&[os("/bin/cat")])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let producer = thread::spawn(move || {
        let mut hasher = Sha256::new();
        let mut written = 0u64;
        for index in 0..16_384u64 {
            let chunk = stream_chunk(index);
            hasher.update(&chunk);
            stdin.write_all(&chunk).unwrap();
            written += chunk.len() as u64;
        }
        drop(stdin);
        (hasher.finish(), written)
    });
    let mut hasher = Sha256::new();
    let mut read_total = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    while let Ok(size) = stdout.read(&mut buffer) {
        if size == 0 {
            break;
        }
        hasher.update(&buffer[..size]);
        read_total += size as u64;
    }
    let (producer_digest, written) = producer.join().unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(written, 1024 * 1024 * 1024);
    assert_eq!(read_total, written);
    assert_eq!(hasher.finish(), producer_digest, "1 GiB hash mismatch");
}

// --- real daemon smoke (private XDG, fake systemd-run shim on PATH) ---

struct DaemonGuard(Child);

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn real_daemon_windows_refusal_and_daemon_absent_paths() {
    let fx = Fixture::new();
    // Probe argv needs no daemon at all.
    let report = fx.executable_helper("report-x", REPORT);
    let probe = fx.exec(&[report.into(), os("--help")]).output().unwrap();
    assert_eq!(probe.status.code(), Some(0));
    assert!(String::from_utf8(probe.stdout).unwrap().contains("pid="));

    fs::write(
        fx.config.join("vivarium.toml"),
        "[agents.exec-test]\ncmd=\"cat\"\nmemory_reserve_mb=256\n",
    )
    .unwrap();
    // Paths::from_env reads $XDG_CONFIG_HOME/vivarium/vivarium.toml.
    let nested = fx.config.join("vivarium");
    fs::create_dir_all(&nested).unwrap();
    fs::rename(
        fx.config.join("vivarium.toml"),
        nested.join("vivarium.toml"),
    )
    .unwrap();

    let uid = unsafe { libc::geteuid() };
    let mut daemon_cmd = Command::new(env!("CARGO_BIN_EXE_vivarium"));
    daemon_cmd
        .arg("daemon")
        .env("XDG_RUNTIME_DIR", &fx.runtime)
        .env("XDG_STATE_HOME", &fx.state)
        .env("XDG_CONFIG_HOME", &fx.config)
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path=/run/user/{uid}/bus"),
        );
    let mut daemon = DaemonGuard(daemon_cmd.spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let ready = fx
            .command()
            .args(["ls"])
            .output()
            .is_ok_and(|o| o.status.code() == Some(0));
        if ready {
            break;
        }
        assert!(Instant::now() < deadline, "test daemon never became ready");
        thread::sleep(Duration::from_millis(100));
    }

    // Deterministic placement refusal against the real daemon probe.
    let refused = fx
        .exec(&[os("/mnt/c/vivarium-nonexistent/tool.exe")])
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(78), "{refused:?}");
    assert!(refused.stdout.is_empty());
    let stderr = String::from_utf8(refused.stderr).unwrap();
    assert!(
        stderr.starts_with("vivarium: refused: windows_binary:"),
        "{stderr}"
    );

    drop(daemon.0.kill());
    let _ = daemon.0.wait();
    std::mem::forget(daemon);
}

#[test]
#[ignore = "real-cgroup: requires systemd --user; run --ignored under memgate inside a vvtest scope"]
fn scope_check_reads_back_kernel_limits() {
    // D3: inside a real scope, --vivarium-scope-check must refuse
    // (exit 78, payload never runs) when the kernel memory.max does
    // not match the requested limit, and exec the payload when the
    // scope was created with the matching MemoryMax property.
    let bin = env!("CARGO_BIN_EXE_vivarium");
    let dir = tempdir().unwrap();
    let marker = dir.path().join("ran.marker");
    let slice = format!("vvtest-d123-check-{}.slice", std::process::id());
    let created = Command::new("busctl")
        .args([
            "--user",
            "call",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "StartTransientUnit",
            "ssa(sv)a(sa(sv))",
            &slice,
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
    assert!(created.success(), "create transient slice {slice}");
    let run = |unit: &str, apply_property: bool| {
        let mut cmd = Command::new("systemd-run");
        cmd.args([
            "--user",
            "--quiet",
            "--collect",
            "--scope",
            &format!("--slice={slice}"),
            &format!("--unit={unit}"),
            "--setenv=VIVARIUM_LIMIT_MEMORY_MAX=67108864",
        ]);
        if apply_property {
            cmd.arg("--property=MemoryMax=67108864");
            cmd.arg("--property=MemoryHigh=67108864");
        }
        cmd.args([
            "--",
            bin,
            "--vivarium-scope-check",
            "--",
            "/bin/sh",
            "-c",
            &format!("touch {}", marker.display()),
        ]);
        cmd.output().unwrap()
    };
    // Mismatch (no property): refuse before execve, no marker.
    let out = run("vvtest-d123-check-mismatch.scope", false);
    assert_eq!(
        out.status.code(),
        Some(78),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!marker.exists(), "payload must not run on limit mismatch");
    // Match: payload runs.
    let out = run("vvtest-d123-check-match.scope", true);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(marker.exists(), "payload must run when limits match");
    let _ = Command::new("systemctl")
        .args(["--user", "stop", &slice])
        .status();
}

#[test]
fn d8_terminal_reservation_after_queue_exits_promptly() {
    let fx = Fixture::new();
    let daemon = FakeDaemon::start(&fx.runtime);
    daemon.set_mode(FakeMode::QueuedThenTerminal);
    let mut child = fx
        .exec(&[os("/usr/bin/python3"), os("-I"), fx.report.clone().into()])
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
            panic!("CLI must exit promptly on a terminal reservation error");
        }
        thread::sleep(Duration::from_millis(20));
    };
    assert!(
        !status.success(),
        "terminal reservation must exit non-zero promptly, got {status:?}"
    );
    let requests = daemon.requests.lock().unwrap();
    let prepares = requests
        .iter()
        .filter(|r| r["method"] == "exec.prepare")
        .count();
    assert!(
        prepares <= 3,
        "terminal error must not be retried in a loop, saw {prepares} prepares"
    );
}

#[test]
fn d8_busy_then_queued_then_admitted_succeeds() {
    let fx = Fixture::new();
    let daemon = FakeDaemon::start(&fx.runtime);
    daemon.set_mode(FakeMode::BusyThenQueuedAdmit);
    let output = fx
        .exec(&[os("/usr/bin/python3"), os("-I"), fx.report.clone().into()])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "BUSY mid-wait must retry then succeed: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = daemon.requests.lock().unwrap();
    let prepares = requests
        .iter()
        .filter(|r| r["method"] == "exec.prepare")
        .count();
    assert_eq!(prepares, 3, "busy, queued, admitted");
}

#[test]
fn d8_overload_mid_wait_then_admitted_succeeds() {
    let fx = Fixture::new();
    let daemon = FakeDaemon::start(&fx.runtime);
    daemon.set_mode(FakeMode::QueuedOverloadThenAdmit);
    let output = fx
        .exec(&[os("/usr/bin/python3"), os("-I"), fx.report.clone().into()])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "connection-capacity overload mid-wait must retry then succeed: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = daemon.requests.lock().unwrap();
    let prepares = requests
        .iter()
        .filter(|r| r["method"] == "exec.prepare")
        .count();
    assert_eq!(prepares, 3, "queued, overload, admitted");
}
