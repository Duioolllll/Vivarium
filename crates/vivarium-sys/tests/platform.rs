use std::fs::{self, DirBuilder};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use vivarium_core::{AgentId, Limits, Metric, Platform, PlatformError, PsiResource, MIB};
use vivarium_sys::{cgroup, procfs, tmux, LinuxBackend, LinuxPlatform};

const PAYLOAD: &str = r#"
import os, signal, sys, time
from pathlib import Path
root = Path(sys.argv[1])
def graceful(*_):
    (root / 'graceful').touch()
def term(*_):
    (root / 'term').touch()
signal.signal(signal.SIGINT, graceful)
signal.signal(signal.SIGTERM, term)
if os.fork() == 0:
    os.setsid()
    if os.fork() != 0:
        os._exit(0)
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    data = bytearray(48 * 1024 * 1024)
    data[::4096] = b'x' * (len(data) // 4096)
    (root / 'detached').write_text(str(os.getpid()))
    for _ in range(2000):
        time.sleep(0.02)
    os._exit(0)
(root / 'main').write_text(str(os.getpid()))
for i in range(2000):
    (root / 'progress-tmp').write_text(str(i))
    (root / 'progress-tmp').replace(root / 'progress')
    time.sleep(0.02)
"#;

/// Test slice `MemoryMax` (512 MiB): bounds only the agent scopes this
/// fixture creates under it, never the test binary itself.
const TEST_SLICE_MAX_BYTES: u64 = 512 * 1024 * 1024;

fn slice_control_group(name: &str) -> Option<String> {
    let output = Command::new("systemctl")
        .args(["--user", "show", "-p", "ControlGroup", "--value", name])
        .output()
        .ok()?;
    let group = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!group.is_empty()).then_some(group)
}

fn slice_peak_bytes(name: &str) -> Option<u64> {
    let group = slice_control_group(name)?;
    fs::read_to_string(
        Path::new(cgroup::MOUNT)
            .join(group.trim_start_matches('/'))
            .join("memory.peak"),
    )
    .ok()?
    .trim()
    .parse()
    .ok()
}

/// Create the fixture's transient `vvtest-*` slice (D78/D93 isolation).
/// No unit file and no `systemctl --user daemon-reload`: the slice is a
/// transient unit in the user manager and is stopped by the fixture.
fn start_test_slice(name: &str) {
    let output = Command::new("busctl")
        .args([
            "--user",
            "call",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "StartTransientUnit",
            "ssa(sv)a(sa(sv))",
            name,
            "fail",
            "2",
            "MemoryMax",
            "t",
            &TEST_SLICE_MAX_BYTES.to_string(),
            "MemorySwapMax",
            "t",
            "0",
            "0",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "transient slice {name} not started: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    eventually(|| slice_peak_bytes(name).map(|_| ()));
}

fn stop_test_slice(name: &str) {
    let _ = Command::new("systemctl")
        .args(["--user", "stop", name])
        .output();
}

struct Fixture {
    root: PathBuf,
    agent: AgentId,
    slice: String,
}

impl Fixture {
    fn new() -> Self {
        let salt = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        let key = format!("{}-{salt:x}", std::process::id());
        let root = std::env::temp_dir().join(format!("vsy-{key}"));
        DirBuilder::new().mode(0o700).create(&root).unwrap();
        let agent = AgentId(format!("vivarium-test-{key}"));
        // `_`, not `-`, inside the unique part: systemd treats every `-` in a
        // slice name as a parent level, so a dashed suffix left one empty
        // per-run parent slice (`vvtest-p2-<pid>.slice`) active per run.
        let slice = format!("vvtest-p2-{}.slice", key.replace('-', "_"));
        start_test_slice(&slice);
        Self { root, agent, slice }
    }

    fn platform(&self) -> LinuxPlatform {
        // The adapter has no *_and_slice constructor; build the backend
        // directly and wrap it (test-fixture workaround, no product change).
        LinuxPlatform::from_backend(
            LinuxBackend::with_pane_executable_and_slice(
                self.root.join("p"),
                env!("CARGO_BIN_EXE_vivarium-pane"),
                self.slice.clone(),
            )
            .unwrap(),
        )
    }

    fn argv(&self) -> Vec<String> {
        vec![
            "python3".into(),
            "-c".into(),
            PAYLOAD.into(),
            self.root.display().to_string(),
        ]
    }

    fn wait_payload(&self) -> (procfs::Process, procfs::Process) {
        let main = self.root.join("main");
        let detached = self.root.join("detached");
        eventually(|| {
            proc_from_file(&main)
                .zip(proc_from_file(&detached))
                .filter(|(main, child)| {
                    child.ppid != main.pid && child.pgid != main.pgid && child.sid != main.sid
                })
        })
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // SAFETY: geteuid only reads the calling process's effective UID.
        let uid = unsafe { libc::geteuid() };
        if let Ok(items) = fs::read_dir(
            self.root
                .join("p")
                .join(format!("agent-{}", self.agent))
                .join(format!("tmux-{uid}")),
        ) {
            // Tests below also verify successful cleanup using the returned socket.
            for path in items.flatten().map(|entry| entry.path()) {
                if path.file_name().is_some_and(|name| name == "runtime") {
                    let _ = Command::new("tmux")
                        .arg("-S")
                        .arg(path)
                        .arg("kill-server")
                        .output();
                }
            }
        }
        let _ = Command::new("systemctl")
            .args(["--user", "stop", &format!("agent-{}.scope", self.agent)])
            .output();
        for name in ["main", "detached"] {
            if let Some(process) = proc_from_file(&self.root.join(name)) {
                let path = Path::new("/proc")
                    .join(process.pid.to_string())
                    .join("environ");
                let expected = format!("{}={}", tmux::AGENT_ENV, self.agent);
                if fs::read(path).is_ok_and(|bytes| {
                    bytes
                        .split(|byte| *byte == 0)
                        .any(|entry| entry == expected.as_bytes())
                }) {
                    let _ = Command::new("kill")
                        .args(["-KILL", &process.pid.to_string()])
                        .output();
                }
            }
        }
        if let Some(peak) = slice_peak_bytes(&self.slice) {
            println!(
                "VVTEST_SLICE_PEAK slice={} peak_bytes={peak} max_bytes={TEST_SLICE_MAX_BYTES}",
                self.slice
            );
        }
        stop_test_slice(&self.slice);
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn proc_from_file(path: &Path) -> Option<procfs::Process> {
    let pid = fs::read_to_string(path).ok()?.parse().ok()?;
    procfs::process(pid)
        .ok()
        .flatten()
        .filter(procfs::Process::live)
}

fn alive(process: &procfs::Process) -> bool {
    procfs::process(process.pid)
        .unwrap()
        .is_some_and(|p| p.live() && p.start_ticks == process.start_ticks)
}

fn eventually<T>(mut observe: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(value) = observe() {
            return value;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "condition not observed in five seconds"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn put_tmux_token(record: &vivarium_core::OwnershipRecord, token: &str) {
    let result = Command::new("tmux")
        .args([
            "-S",
            &record.tmux_socket,
            "set-environment",
            "-t",
            &record.tmux_session,
            tmux::OWNER_ENV,
            token,
        ])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn host_memory_is_measured() {
    let memory = procfs::host_memory().unwrap();
    assert!(memory.total > 0);
    assert!(memory.available <= memory.total);
    assert!(memory.swap_free <= memory.swap_total);
}

#[test]
#[ignore = "requires systemd --user, owned delegated cgroups, tmux and python3"]
fn delegated_lifecycle() {
    let fixture = Fixture::new();
    let platform = fixture.platform();
    let caps = platform.capabilities();
    println!("doctor = {caps:?}");
    assert!(caps.cgroup2 && caps.delegated_memory && caps.delegated_cpu && caps.delegated_pids);
    assert!(caps.memory_reclaim && caps.cgroup_freeze && caps.cgroup_kill);
    assert!(matches!(
        platform.host_psi(PsiResource::Memory).unwrap(),
        Metric::Value(_)
    ));
    let agent = &fixture.agent;
    let limits = Limits {
        memory_high: Some(100 * MIB + 15),
        memory_max: Some(128 * MIB + 15),
        pids_max: Some(32),
        cpu_weight: Some(50),
        cpu_max: Some((50_000, 100_000)),
        ..Limits::default()
    };
    platform.create_agent_scope(agent, &limits).unwrap();
    let record = platform
        .launch_agent_with_registration(
            agent,
            &fixture.root,
            &fixture.argv(),
            None,
            &limits,
            |record| {
                assert!(!fixture.root.join("main").exists());
                platform.check_ownership(record)?;
                Ok(())
            },
        )
        .unwrap();
    let (main, detached) = fixture.wait_payload();
    assert_eq!(detached.ppid, record.root_pid);
    let pane_group = Path::new(cgroup::MOUNT).join(record.cgroup.trim_start_matches('/'));
    let agent_group = pane_group.parent().unwrap();
    let group = agent_group.parent().unwrap();
    let scope = group.parent().unwrap();
    assert!(
        record
            .cgroup
            .contains(&format!("/{}/agent-vivarium-test-", fixture.slice)),
        "cgroup {} is not under the test slice {}",
        record.cgroup,
        fixture.slice
    );
    assert_eq!(
        fs::read_to_string(group.join("memory.max")).unwrap().trim(),
        (128 * MIB).to_string()
    );
    assert_eq!(
        fs::read_to_string(group.join("memory.high"))
            .unwrap()
            .trim(),
        (100 * MIB).to_string()
    );
    assert_eq!(
        fs::read_to_string(group.join("memory.oom.group"))
            .unwrap()
            .trim(),
        "1"
    );
    assert_eq!(
        fs::read_to_string(group.join("pids.max")).unwrap().trim(),
        "32"
    );
    assert_eq!(
        fs::read_to_string(group.join("cpu.max")).unwrap().trim(),
        "50000 100000"
    );

    let usage = platform.usage(agent).unwrap();
    println!("usage = {usage:?}");
    assert!(usage.memory_current >= 40 * MIB);
    assert!(matches!(usage.memory_peak, Metric::Value(bytes) if bytes >= usage.memory_current));
    assert!(matches!(usage.pids, Metric::Value(count) if count >= 3));
    assert!(matches!(usage.cpu_usage_usec, Metric::Value(_)));
    assert!(matches!(usage.memory_pressure, Metric::Value(_)));
    assert_eq!(usage.oom_kill, Metric::Value(0));

    let orphan = platform.audit(&[]).unwrap();
    assert!(orphan.unregistered_slots[agent].contains(&detached.pid));
    assert!(orphan.token_orphans.contains(&main.pid));
    assert!(matches!(
        platform.terminate(&record, Duration::ZERO),
        Err(PlatformError::NotOwned { .. })
    ));
    let mut wrong = record.clone();
    wrong.root_start_ticks += 1;
    platform.register_ownership(wrong).unwrap();
    assert!(matches!(
        platform.set_limits(&record, &limits),
        Err(PlatformError::NotOwned { .. })
    ));
    platform.register_ownership(record.clone()).unwrap();
    put_tmux_token(&record, "mismatch");
    assert!(matches!(
        platform.terminate(&record, Duration::ZERO),
        Err(PlatformError::NotOwned { .. })
    ));
    put_tmux_token(&record, &record.owner_token);
    fs::write(
        scope.join("manager/cgroup.procs"),
        record.root_pid.to_string(),
    )
    .unwrap();
    assert!(matches!(
        platform.set_limits(&record, &limits),
        Err(PlatformError::NotOwned { .. })
    ));
    assert!(platform.usage(agent).is_ok() && alive(&main) && alive(&detached));
    fs::write(pane_group.join("cgroup.procs"), record.root_pid.to_string()).unwrap();
    platform.check_ownership(&record).unwrap();

    let token_only = ChildGuard(
        Command::new("sleep")
            .arg("15")
            .env(tmux::AGENT_ENV, &agent.0)
            .env(tmux::OWNER_ENV, &record.owner_token)
            .spawn()
            .unwrap(),
    );
    let orphan = eventually(|| {
        let report = platform.audit(&[]).unwrap();
        report
            .token_orphans
            .contains(&token_only.0.id())
            .then_some(report)
    });
    assert!(orphan.token_orphans.contains(&token_only.0.id()));
    assert!(platform
        .audit(std::slice::from_ref(&record))
        .unwrap()
        .token_orphans
        .contains(&token_only.0.id()));
    drop(token_only);
    drop(platform);
    let recovered = fixture.platform();
    assert_eq!(
        recovered
            .audit(std::slice::from_ref(&record))
            .unwrap()
            .recovered
            .as_slice(),
        std::slice::from_ref(agent)
    );
    recovered.register_ownership(record.clone()).unwrap();

    let controls = recovered.pressure_controls(agent).unwrap();
    assert_eq!(controls.memory_high, Metric::Value(Some(100 * MIB)));
    assert_eq!(controls.cpu_weight, Metric::Value(50));
    assert_eq!(controls.cpu_max, Metric::Value(Some((50_000, 100_000))));
    assert_eq!(controls.children_frozen, Metric::Value((false, false)));
    let controls = recovered.pressure_controls(agent).unwrap();
    assert_eq!(controls.memory_high, Metric::Value(Some(100 * MIB)));
    assert_eq!(controls.cpu_weight, Metric::Value(50));
    assert_eq!(controls.cpu_max, Metric::Value(Some((50_000, 100_000))));
    assert_eq!(controls.children_frozen, Metric::Value((false, false)));
    assert!(
        matches!(recovered.admission_usage(&record).unwrap(), Metric::Value(bytes) if bytes >= 40 * MIB)
    );

    recovered.clear_cpu_max(&record).unwrap();
    assert_eq!(
        fs::read_to_string(group.join("cpu.max")).unwrap().trim(),
        "max 100000"
    );
    recovered.freeze_children(&record, true).unwrap();
    let controls = recovered.pressure_controls(agent).unwrap();
    assert_eq!(controls.children_frozen, Metric::Value((true, true)));
    assert_eq!(controls.cpu_max, Metric::Value(None));
    let controls = recovered.pressure_controls(agent).unwrap();
    assert_eq!(controls.cpu_max, Metric::Value(None));
    assert_eq!(controls.children_frozen, Metric::Value((true, true)));
    let freeze = fs::read_to_string(agent_group.join("tasks/children/cgroup.events")).unwrap();
    assert!(freeze.contains("frozen 1"));
    assert!(procfs::evidence(detached.pid)
        .unwrap()
        .unwrap()
        .cgroup
        .unwrap()
        .ends_with("/tasks/children"));
    assert!(procfs::evidence(main.pid)
        .unwrap()
        .unwrap()
        .cgroup
        .unwrap()
        .ends_with("/tasks/main"));
    let progress = fs::read_to_string(fixture.root.join("progress")).unwrap();
    eventually(|| {
        (fs::read_to_string(fixture.root.join("progress")).unwrap() != progress).then_some(())
    });
    recovered.freeze_children(&record, false).unwrap();
    assert!(
        fs::read_to_string(agent_group.join("tasks/children/cgroup.events"))
            .unwrap()
            .contains("frozen 0")
    );

    let room = recovered.swap_room(agent);
    println!("swap room = {room:?}");
    if let Metric::Value(bytes) = room {
        if bytes >= 8 * MIB {
            let started = Instant::now();
            let freed = match recovered.reclaim(&record, 8 * MIB) {
                Ok(freed) => freed,
                Err(PlatformError::Io { source, .. })
                    if source.kind() == std::io::ErrorKind::WouldBlock =>
                {
                    0
                }
                Err(err) => panic!("memory.reclaim failed: {err}"),
            };
            println!(
                "memory.reclaim requested {} bytes, freed {freed} bytes in {:?}",
                8 * MIB,
                started.elapsed()
            );
            // memory.reclaim is best effort: the kernel may find nothing reclaimable at
            // that instant (S3: ~0 without swap room). The call must succeed; the amount
            // freed is measured, not guaranteed.
            assert!(
                freed <= 128 * MIB,
                "reclaim reported more than the memory.max allows"
            );
        }
    }
    let stop_at = Instant::now();
    let remaining = recovered
        .terminate(&record, Duration::from_millis(120))
        .unwrap();
    println!(
        "delegated termination: {} observed live processes, {remaining} remaining, {:?}",
        3,
        stop_at.elapsed()
    );
    assert_eq!(remaining, 0);
    assert!(fixture.root.join("graceful").exists() && fixture.root.join("term").exists());
    assert!(!alive(&main) && !alive(&detached));
    eventually(|| (!scope.exists() && !Path::new(&record.tmux_socket).exists()).then_some(()));
    assert!(recovered.agent_exited(&record).unwrap());
    assert_eq!(
        recovered
            .audit(&[record])
            .unwrap()
            .rows_without_process
            .as_slice(),
        std::slice::from_ref(agent)
    );
}

#[test]
#[ignore = "requires tmux and python3"]
fn process_group_fallback() {
    let fixture = Fixture::new();
    let platform = fixture.platform().with_process_group_fallback();
    let caps = platform.capabilities();
    assert!(
        !caps.delegated_memory && !caps.cgroup_freeze && !caps.cgroup_kill && !caps.memory_reclaim
    );
    let agent = &fixture.agent;
    let record = platform
        .launch_agent(
            agent,
            &fixture.root,
            &fixture.argv(),
            None,
            &Limits::default(),
        )
        .unwrap();
    let (main, detached) = fixture.wait_payload();
    assert_eq!(detached.ppid, record.root_pid);
    platform.register_ownership(record.clone()).unwrap();
    platform.check_ownership(&record).unwrap();
    let usage = platform.usage(agent).unwrap();
    println!("process-group usage = {usage:?}");
    assert!(usage.memory_current >= 40 * MIB);
    assert_eq!(usage.memory_peak, Metric::Unavailable);
    assert_eq!(usage.swap_current, Metric::Unavailable);
    assert_eq!(usage.oom_kill, Metric::Unavailable);
    assert!(matches!(
        platform.freeze_children(&record, true),
        Err(PlatformError::Unavailable(_))
    ));
    let started = Instant::now();
    let remaining = platform
        .terminate(&record, Duration::from_millis(80))
        .unwrap();
    println!(
        "process-group termination: {remaining} remaining in {:?}",
        started.elapsed()
    );
    assert_eq!(remaining, 0);
    assert!(fixture.root.join("graceful").exists() && fixture.root.join("term").exists());
    assert!(!alive(&main) && !alive(&detached));
    assert!(platform.agent_exited(&record).unwrap());

    let shim_dir = fixture.root.join("shims");
    fs::create_dir(&shim_dir).unwrap();
    let command = vec![
        "sh".into(),
        "-c".into(),
        "printf '%s %s' \"$VIVARIUM_AGENT_ID\" \"${PATH%%:*}\" > info; exit 7".into(),
    ];
    let fast = platform
        .launch_agent(
            agent,
            &fixture.root,
            &command,
            Some(&shim_dir),
            &Limits::default(),
        )
        .unwrap();
    eventually(|| platform.agent_exited(&fast).unwrap().then_some(()));
    assert_eq!(platform.agent_exit_code(&fast).unwrap(), Metric::Value(7));
    assert_eq!(
        fs::read_to_string(fixture.root.join("info")).unwrap(),
        format!("{agent} {}", shim_dir.display())
    );
    platform.release_exited(&fast).unwrap();
    assert!(!Path::new(&fast.tmux_socket).exists());
}

#[test]
#[ignore = "requires a delegated memory cgroup and tmux"]
fn rejects_exec_failure_and_releases_resources() {
    let fixture = Fixture::new();
    let platform = fixture.platform();
    assert!(platform.capabilities().delegated_memory);
    let rejected = platform.launch_agent_with_registration(
        &fixture.agent,
        &fixture.root,
        &fixture.argv(),
        None,
        &Limits::default(),
        |_| Err(PlatformError::Other("fixture rejected registration".into())),
    );
    assert!(rejected.is_err());
    assert!(!fixture.root.join("main").exists());
    let unit = format!("agent-{}.scope", fixture.agent);
    wait_inactive(&unit);

    let argv = vec!["/dev/null/no-workload".into()];
    let mut prepared = None;
    let error = platform
        .launch_agent_with_registration(
            &fixture.agent,
            &fixture.root,
            &argv,
            None,
            &Limits::default(),
            |record| {
                prepared = Some(record.clone());
                Ok(())
            },
        )
        .unwrap_err();
    wait_inactive(&unit);
    let prepared = prepared.unwrap_or_else(|| panic!("failed before registration: {error}"));
    assert!(platform.agent_exited(&prepared).unwrap());
    let slot = fixture
        .root
        .join("p")
        .join(format!("agent-{}", fixture.agent));
    assert!(slot.join("ownership.json").is_file());
    // Simulate the cleanup older versions performed after an exec failure.
    fs::remove_dir_all(slot).unwrap();
    assert!(platform.agent_exited(&prepared).unwrap());
}

fn wait_inactive(unit: &str) {
    eventually(|| {
        let status = Command::new("systemctl")
            .args(["--user", "is-active", "--quiet", unit])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        (!status.success()).then_some(())
    });
}

#[test]
#[ignore = "requires a delegated cgroup and tmux"]
fn refuses_workload_when_pane_moves_during_launch() {
    let fixture = Fixture::new();
    let platform = fixture.platform();
    assert!(platform.capabilities().delegated_memory);
    let mut prepared = None;
    let result = platform.launch_agent_with_registration(
        &fixture.agent,
        &fixture.root,
        &fixture.argv(),
        None,
        &Limits::default(),
        |record| {
            prepared = Some(record.clone());
            let pane = Path::new(cgroup::MOUNT).join(record.cgroup.trim_start_matches('/'));
            let scope = pane.ancestors().nth(3).unwrap();
            fs::write(
                scope.join("manager/cgroup.procs"),
                record.root_pid.to_string(),
            )
            .unwrap();
            Ok(())
        },
    );
    assert!(matches!(result, Err(PlatformError::NotOwned { .. })));
    assert!(!fixture.root.join("main").exists());
    wait_inactive(&format!("agent-{}.scope", fixture.agent));
    assert!(platform.agent_exited(&prepared.unwrap()).unwrap());
}

#[test]
#[ignore = "requires tmux"]
fn retries_incomplete_slot_and_keeps_proof_of_failed_spawn_in_fallback() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    let fixture = Fixture::new();
    let platform = fixture.platform().with_process_group_fallback();
    let slot = fixture
        .root
        .join("p")
        .join(format!("agent-{}", fixture.agent));
    let (slot, socket) = {
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700).create(&slot).unwrap();
        // A socket in a partial slot can still belong to a running tmux server.
        let socket = slot
            .join(format!("tmux-{}", unsafe { libc::getuid() }))
            .join("runtime");
        fs::create_dir(socket.parent().unwrap()).unwrap();
        fs::set_permissions(socket.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
        (slot, socket)
    };
    let listener = UnixListener::bind(&socket).unwrap();
    let argv = vec!["/dev/null/no-workload".into()];
    assert!(matches!(
        platform.launch_agent(
            &fixture.agent,
            &fixture.root,
            &argv,
            None,
            &Limits::default()
        ),
        Err(PlatformError::NotOwned { .. })
    ));
    assert!(socket.exists());
    drop(listener);

    let mut prepared = None;
    assert!(platform
        .launch_agent_with_registration(
            &fixture.agent,
            &fixture.root,
            &argv,
            None,
            &Limits::default(),
            |record| {
                prepared = Some(record.clone());
                Ok(())
            },
        )
        .is_err());
    let prepared = prepared.unwrap();
    eventually(|| {
        platform
            .agent_exited(&prepared)
            .ok()
            .filter(|exited| *exited)
    });
    assert!(slot.join("ownership.json").exists());
    let retried = platform
        .launch_agent(
            &fixture.agent,
            &fixture.root,
            &["/bin/true".into()],
            None,
            &Limits::default(),
        )
        .unwrap();
    eventually(|| {
        platform
            .agent_exited(&retried)
            .ok()
            .filter(|exited| *exited)
    });
    platform.release_exited(&retried).unwrap();
}

#[test]
#[ignore = "requires a delegated memory cgroup, tmux and python3"]
fn hard_limit_kills_whole_workload_and_preserves_oom_evidence() {
    let fixture = Fixture::new();
    let platform = fixture.platform();
    assert!(platform.capabilities().delegated_memory);
    let root = fixture.root.display().to_string();
    let payload = r#"
from pathlib import Path
import os, sys, time
root = Path(sys.argv[1])
for name in ('detached', 'build'):
    if os.fork() == 0:
        (root / name).write_text(str(os.getpid()))
        time.sleep(30)
        os._exit(0)
(root / 'main').write_text(str(os.getpid()))
(root / 'ready').touch()
while not (root / 'allocate').exists():
    time.sleep(0.01)
payload = bytearray(128 * 1024 * 1024)
payload[::4096] = b'x' * (len(payload) // 4096)
(root / 'allocated').touch()
"#;
    let limits = Limits {
        memory_max: Some(64 * MIB),
        memory_swap_max: Some(0),
        ..Limits::default()
    };
    let argv = vec!["python3".into(), "-c".into(), payload.into(), root];
    let record = platform
        .launch_agent(&fixture.agent, &fixture.root, &argv, None, &limits)
        .unwrap();
    let pane = Path::new(cgroup::MOUNT).join(record.cgroup.trim_start_matches('/'));
    let agent = pane.parent().unwrap();
    let group = agent.parent().unwrap();
    let scope = group.parent().unwrap();
    let events = group.join("memory.events");
    eventually(|| fixture.root.join("ready").exists().then_some(()));
    let manager = scope.join("manager");
    assert_eq!(
        fs::read_to_string(manager.join("memory.max"))
            .unwrap()
            .trim(),
        (64 * MIB).to_string()
    );
    assert_eq!(
        fs::read_to_string(manager.join("pids.max")).unwrap().trim(),
        "1"
    );
    let swap_max = manager.join("memory.swap.max");
    if swap_max.exists() {
        assert_eq!(fs::read_to_string(swap_max).unwrap().trim(), "0");
    }
    for action in ["new-window", "split-window"] {
        let output = vivarium_sys::run_bounded(
            Command::new("tmux").args([
                "-S",
                &record.tmux_socket,
                action,
                "-d",
                "/bin/sleep",
                "30",
            ]),
            vivarium_sys::TMUX_TIMEOUT,
        )
        .unwrap();
        assert!(!output.status.success(), "tmux allowed {action}");
    }
    assert_eq!(
        fs::read_to_string(manager.join("pids.current"))
            .unwrap()
            .trim(),
        "1"
    );
    let main = eventually(|| proc_from_file(&fixture.root.join("main")));
    let child = eventually(|| proc_from_file(&fixture.root.join("detached")));
    let build = eventually(|| proc_from_file(&fixture.root.join("build")));
    let supervisor = procfs::process(record.root_pid).unwrap().unwrap();
    platform.register_ownership(record.clone()).unwrap();
    let build_group = platform.prepare_build(&record, main.pid).unwrap().unwrap();
    assert!(build_group.path.starts_with(group.join("builds")));
    fs::write(
        agent.join("tasks/children/cgroup.procs"),
        child.pid.to_string(),
    )
    .unwrap();
    fs::write(build_group.path.join("cgroup.procs"), build.pid.to_string()).unwrap();
    let baseline = platform.memory_events(&record).unwrap();
    assert_eq!(baseline.memory_max, Some(64 * MIB));
    assert_eq!(baseline.oom_kill, 0);
    assert_eq!(
        fs::read_to_string(group.join("memory.oom.group"))
            .unwrap()
            .trim(),
        "1"
    );
    drop(platform);

    fs::write(fixture.root.join("allocate"), "").unwrap();
    eventually(|| {
        [&main, &child, &build, &supervisor]
            .into_iter()
            .all(|process| !alive(process))
            .then_some(())
    });
    assert!(!fixture.root.join("allocated").exists());
    assert!(
        events.is_file(),
        "tmux must retain the scope after group OOM"
    );
    eventually(|| {
        let output = Command::new("tmux")
            .args([
                "-S",
                &record.tmux_socket,
                "list-panes",
                "-F",
                "#{pane_dead}",
            ])
            .output()
            .unwrap();
        (output.status.success() && output.stdout == b"1\n").then_some(())
    });

    let recovered = fixture.platform();
    assert!(recovered.agent_exited(&record).unwrap());
    recovered.release_exited(&record).unwrap();
    eventually(|| (!scope.exists() && !Path::new(&record.tmux_socket).exists()).then_some(()));
    let end = recovered.memory_events(&record).unwrap();
    assert_eq!(end.memory_max, baseline.memory_max);
    assert!(end.oom_kill > baseline.oom_kill, "{end:?}");
    assert!(end.oom_group_kill > baseline.oom_group_kill, "{end:?}");
}
