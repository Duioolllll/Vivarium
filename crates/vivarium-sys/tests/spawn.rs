//! DaemonSpawn supervisor end-to-end (ARCH §2.4): ready/GO gate,
//! bytes argv, inherited stdio, status file, PTY controlling
//! terminal. The supervisor binary is the real `vivarium-pane`.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use vivarium_sys::spawn::{Go, Ready, SpawnSpec};

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn spec(argv: Vec<Vec<u8>>, mode: &str) -> SpawnSpec {
    SpawnSpec {
        generation: 3,
        boot_id: "boot-test".into(),
        argv_hex: argv.iter().map(|a| hex(a)).collect(),
        cwd: "/tmp".into(),
        env_hex: vec![(hex(b"PATH"), hex(b"/usr/bin:/bin"))],
        mode: mode.into(),
        rows: 24,
        cols: 80,
        owner_nonce: "nonce-test".into(),
        agent_id: "agent-test".into(),
    }
}

struct Slot {
    _root: TempDir,
    dir: PathBuf,
}

impl Slot {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("slot");
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        Self { _root: root, dir }
    }

    fn write_spec(&self, spec: &SpawnSpec) {
        fs::write(
            self.dir.join("spawn-spec.json"),
            serde_json::to_string(spec).unwrap(),
        )
        .unwrap();
    }

    fn spawn_supervisor(&self, stdin: Stdio, stdout: Stdio, stderr: Stdio) -> Child {
        Command::new(env!("CARGO_BIN_EXE_vivarium-pane"))
            .arg("--vivarium-supervise")
            .arg(&self.dir)
            .stdin(stdin)
            .stdout(stdout)
            .stderr(stderr)
            .spawn()
            .unwrap()
    }

    /// Poll ready.json, then write the matching GO.
    fn go(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(text) = fs::read_to_string(self.dir.join("ready.json")) {
                let ready: Ready = serde_json::from_str(&text).unwrap();
                assert!(!ready.boot_id.is_empty(), "ready boot id");
                let go = Go {
                    generation: 3,
                    boot_id: ready.boot_id.clone(),
                    supervisor_pid: ready.pid,
                    supervisor_ticks: ready.ticks,
                };
                fs::write(
                    self.dir.join("go.json"),
                    serde_json::to_string(&go).unwrap(),
                )
                .unwrap();
                return;
            }
            assert!(Instant::now() < deadline, "supervisor never became ready");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn status(&self) -> vivarium_sys::supervise::SupervisorStatus {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let path = self.dir.join("supervisor-status.json");
            if let Ok(text) = fs::read_to_string(&path) {
                if let Ok(status) =
                    serde_json::from_str::<vivarium_sys::supervise::SupervisorStatus>(&text)
                {
                    return status;
                }
            }
            assert!(Instant::now() < deadline, "no supervisor status file");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn pipe_pair() -> (File, File) {
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
    let read = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let write = unsafe { std::fs::File::from_raw_fd(fds[1]) };
    (read, write)
}

/// Read to EOF with a hard deadline: a hang fails fast and can never
/// hold the shared memgate slot (PM disk/hang notice).
fn read_to_eof_deadline(file: &mut File, timeout: Duration) -> Vec<u8> {
    let deadline = Instant::now() + timeout;
    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        assert!(
            Instant::now() < deadline,
            "read deadline exceeded ({} bytes read)",
            out.len()
        );
        let mut pfd = libc::pollfd {
            fd: file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        let ms = remaining.as_millis().min(100) as libc::c_int;
        let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
        assert!(rc >= 0, "poll: {}", std::io::Error::last_os_error());
        if rc == 0 {
            continue;
        }
        match file.read(&mut chunk) {
            Ok(0) => return out,
            Ok(n) => out.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => panic!("read: {e}"),
        }
    }
}

/// Wait for the supervisor with a hard deadline (kill on expiry).
fn wait_supervisor(child: &mut Child) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait().unwrap() {
            Some(_) => return,
            None => {
                assert!(Instant::now() < deadline, "supervisor deadline exceeded");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

use std::os::fd::FromRawFd;

#[test]
fn stdio_cat_round_trip_and_status_file() {
    let slot = Slot::new();
    slot.write_spec(&spec(vec![b"/bin/cat".to_vec()], "stdio"));
    let (mut out_read, out_write) = pipe_pair();
    let (in_read, mut in_write) = pipe_pair();
    let mut supervisor = slot.spawn_supervisor(
        Stdio::from(in_read),
        Stdio::from(out_write),
        Stdio::inherit(),
    );
    slot.go();
    let payload = b"hello\x00binary\xffworld";
    in_write.write_all(payload).unwrap();
    drop(in_write);
    let got = read_to_eof_deadline(&mut out_read, Duration::from_secs(10));
    assert_eq!(got, payload);
    let status = slot.status();
    assert_eq!(status.metric(), Some(0));
    assert_eq!(status.generation, 3);
    wait_supervisor(&mut supervisor);
}

#[test]
fn argv_bytes_round_trip() {
    let slot = Slot::new();
    let script = slot.dir.join("args.py");
    fs::write(
        &script,
        "import os,sys\nfor a in sys.argv[1:]:\n b=os.fsencode(a); print(f'{len(b)}:{b.hex()}')\n",
    )
    .unwrap();
    let weird = vec![0xffu8, 0xfe, b'$', 0x00 + b'a'];
    slot.write_spec(&spec(
        vec![
            b"/usr/bin/python3".to_vec(),
            script.as_os_str().as_encoded_bytes().to_vec(),
            weird.clone(),
            b"".to_vec(),
            b"with space".to_vec(),
        ],
        "stdio",
    ));
    let (mut out_read, out_write) = pipe_pair();
    let mut supervisor =
        slot.spawn_supervisor(Stdio::null(), Stdio::from(out_write), Stdio::null());
    slot.go();
    let got =
        String::from_utf8(read_to_eof_deadline(&mut out_read, Duration::from_secs(10))).unwrap();
    let expected: Vec<String> = [weird.clone(), b"".to_vec(), b"with space".to_vec()]
        .iter()
        .map(|a| format!("{}:{}", a.len(), hex(a)))
        .collect();
    assert_eq!(got.lines().collect::<Vec<_>>(), expected);
    assert_eq!(slot.status().metric(), Some(0));
    wait_supervisor(&mut supervisor);
}

#[test]
fn exit_codes_and_signal_statuses() {
    for code in [0, 1, 42, 255] {
        let slot = Slot::new();
        slot.write_spec(&spec(
            vec![
                b"/bin/sh".to_vec(),
                b"-c".to_vec(),
                format!("exit {code}").into_bytes(),
            ],
            "stdio",
        ));
        let mut supervisor = slot.spawn_supervisor(Stdio::null(), Stdio::null(), Stdio::null());
        slot.go();
        assert_eq!(slot.status().metric(), Some(code), "exit {code}");
        wait_supervisor(&mut supervisor);
    }
    for signal in [libc::SIGTERM, libc::SIGKILL, libc::SIGINT] {
        let slot = Slot::new();
        let name = match signal {
            libc::SIGTERM => "TERM",
            libc::SIGKILL => "KILL",
            _ => "INT",
        };
        slot.write_spec(&spec(
            vec![
                b"/bin/sh".to_vec(),
                b"-c".to_vec(),
                format!("kill -{name} $$").into_bytes(),
            ],
            "stdio",
        ));
        let mut supervisor = slot.spawn_supervisor(Stdio::null(), Stdio::null(), Stdio::null());
        slot.go();
        let status = slot.status();
        assert_eq!(status.signal, Some(signal), "signal {name}");
        assert_eq!(status.metric(), Some(128 + signal));
        wait_supervisor(&mut supervisor);
    }
}

#[test]
fn inherited_sigign_is_reset_for_workload() {
    let slot = Slot::new();
    slot.write_spec(&spec(
        vec![
            b"/bin/sh".to_vec(),
            b"-c".to_vec(),
            b"grep '^SigIgn:' /proc/self/status".to_vec(),
        ],
        "stdio",
    ));
    let (mut out_read, out_write) = pipe_pair();
    let mut command = Command::new(env!("CARGO_BIN_EXE_vivarium-pane"));
    command
        .arg("--vivarium-supervise")
        .arg(&slot.dir)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_write))
        .stderr(Stdio::null());
    // Ignore SIGUSR1 in the supervisor; the workload must not inherit it.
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
    let mut supervisor = command.spawn().unwrap();
    drop(command); // close parent stdio copies or EOF never arrives
    slot.go();
    let got =
        String::from_utf8(read_to_eof_deadline(&mut out_read, Duration::from_secs(10))).unwrap();
    let mask = u64::from_str_radix(
        got.trim()
            .strip_prefix("SigIgn:")
            .expect("SigIgn line")
            .trim(),
        16,
    )
    .unwrap();
    assert_eq!(
        mask & (1u64 << (libc::SIGUSR1 - 1)),
        0,
        "SIGUSR1 must be default"
    );
    assert_eq!(
        mask & (1u64 << (libc::SIGPIPE - 1)),
        0,
        "SIGPIPE must be default"
    );
    assert_eq!(slot.status().metric(), Some(0));
    wait_supervisor(&mut supervisor);
}

const TTY_WORKLOAD: &str = r#"import os, signal, sys
print(f"isatty={os.isatty(0)},{os.isatty(1)},{os.isatty(2)}", flush=True)
print(f"ttyname={os.ttyname(0)}", flush=True)
def report():
    import shutil
    size = shutil.get_terminal_size()
    print(f"size={size.columns}x{size.lines}", flush=True)
report()
def on_winch(*_):
    report()
signal.signal(signal.SIGWINCH, on_winch)
signal.signal(signal.SIGINT, signal.SIG_DFL)
print("ready", flush=True)
try:
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            break
        sys.stdout.buffer.write(b"echo:" + line)
        sys.stdout.buffer.flush()
except KeyboardInterrupt:
    pass
"#;

#[test]
fn pty_controlling_terminal_winch_and_ctrl_c() {
    let slot = Slot::new();
    let script = slot.dir.join("tty.py");
    fs::write(&script, TTY_WORKLOAD).unwrap();
    slot.write_spec(&spec(
        vec![
            b"/usr/bin/python3".to_vec(),
            script.as_os_str().as_encoded_bytes().to_vec(),
        ],
        "pty",
    ));
    let (master, slave) = vivarium_sys::spawn::openpty().unwrap();
    let mut master_read = master.try_clone().unwrap();
    // Hard-deadline reads: nonblocking master so a hung workload
    // fails the test instead of holding the shared memgate slot.
    unsafe {
        let flags = libc::fcntl(master_read.as_raw_fd(), libc::F_GETFL);
        assert!(flags >= 0);
        assert_eq!(
            libc::fcntl(
                master_read.as_raw_fd(),
                libc::F_SETFL,
                flags | libc::O_NONBLOCK
            ),
            0
        );
    }
    let mut command = Command::new(env!("CARGO_BIN_EXE_vivarium-pane"));
    command
        .arg("--vivarium-supervise")
        .arg(&slot.dir)
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::from(slave))
        .env("PATH", "/usr/bin:/bin");
    let master_fd = master.as_raw_fd();
    unsafe {
        command.pre_exec(move || {
            // Hand the supervisor the master as fd 3 (production
            // daemon dup2s it the same way before systemd-run).
            if libc::dup2(master_fd, 3) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            // Clear CLOEXEC so fd 3 survives the supervisor exec.
            let flags = libc::fcntl(3, libc::F_GETFD);
            if flags < 0 || libc::fcntl(3, libc::F_SETFD, flags & !libc::FD_CLOEXEC) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut supervisor = command.spawn().unwrap();
    slot.go();

    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut text = String::new();
    while !text.contains("ready") {
        assert!(Instant::now() < deadline, "workload never ready: {text}");
        match master_read.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                text = String::from_utf8_lossy(&buf).replace('\r', "");
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("master read: {e}"),
        }
    }
    assert!(text.contains("isatty=True,True,True"), "{text}");
    assert!(text.contains("ttyname=/dev/pts/"), "{text}");
    assert!(text.contains("size=80x24"), "{text}");

    // Master.sock re-offers the master fd (daemon-restart R-6 path).
    let sock = UnixStream::connect(slot.dir.join("master.sock")).unwrap();
    let mut one = [0u8; 1];
    let (n, fds) = vivarium_sys::recv_rights(sock.as_raw_fd(), &mut one, 1).unwrap();
    assert_eq!((n, fds.len()), (1, 1), "master fd re-offered");

    // TIOCSWINSZ on the master delivers SIGWINCH to the fg group.
    vivarium_sys::spawn::set_window_size(master.as_raw_fd(), 40, 132).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !text.contains("size=132x40") {
        assert!(
            Instant::now() < deadline,
            "SIGWINCH size never seen: {text}"
        );
        let mut c = [0u8; 1024];
        match master_read.read(&mut c) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&c[..n]);
                text = String::from_utf8_lossy(&buf).replace('\r', "");
            }
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }

    // ^C byte reaches the foreground group as SIGINT.
    let mut writer = master.try_clone().unwrap();
    writer.write_all(b"\x03").unwrap();
    let status = slot.status();
    assert_eq!(
        status.signal,
        Some(libc::SIGINT),
        "ctrl-C must kill by SIGINT"
    );
    wait_supervisor(&mut supervisor);
}

#[test]
fn no_go_means_no_workload_execution() {
    let slot = Slot::new();
    let marker = slot.dir.join("ran");
    let script = slot.dir.join("touch.py");
    fs::write(&script, format!("open({:?}, 'w').write('ran')\n", marker)).unwrap();
    slot.write_spec(&spec(
        vec![
            b"/usr/bin/python3".to_vec(),
            script.as_os_str().as_encoded_bytes().to_vec(),
        ],
        "stdio",
    ));
    let mut supervisor = slot.spawn_supervisor(Stdio::null(), Stdio::null(), Stdio::null());
    // Ready arrives but GO is withheld: nothing may run.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !slot.dir.join("ready.json").exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(300));
    assert!(!marker.exists(), "workload ran before GO (R-3)");
    slot.go();
    let _ = slot.status();
    assert!(marker.exists());
    wait_supervisor(&mut supervisor);
}
