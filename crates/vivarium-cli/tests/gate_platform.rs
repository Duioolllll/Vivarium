use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use tempfile::{tempdir, TempDir};
use vivarium_daemon::Client;
use vivarium_sys::{cgroup, procfs};

/// Test slice `MemoryMax` (512 MiB); see vivarium-sys tests/platform.rs.
const TEST_SLICE_MAX_BYTES: u64 = 512 * 1024 * 1024;

fn unique_suffix() -> String {
    let salt = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    format!("{}-{salt:x}", std::process::id())
}

fn slice_control_group(name: &str) -> Option<String> {
    let output = Command::new("systemctl")
        .args(["--user", "show", "-p", "ControlGroup", "--value", name])
        .output()
        .ok()?;
    let group = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!group.is_empty()).then_some(group)
}

/// Create the test's transient `vvtest-*` slice (D78/D93): no unit
/// file, no `systemctl --user daemon-reload`.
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
    until(Duration::from_secs(5), || slice_control_group(name));
}

fn stop_test_slice(name: &str) {
    if let Some(group) = slice_control_group(name) {
        if let Ok(peak) = fs::read_to_string(
            Path::new(cgroup::MOUNT)
                .join(group.trim_start_matches('/'))
                .join("memory.peak"),
        ) {
            println!(
                "VVTEST_SLICE_PEAK slice={name} peak_bytes={} max_bytes={TEST_SLICE_MAX_BYTES}",
                peak.trim()
            );
        }
    }
    let _ = Command::new("systemctl")
        .args(["--user", "stop", name])
        .output();
}

/// Removes a named test container on drop, including on panic.
struct DockerGuard(String);

impl Drop for DockerGuard {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "-f", &self.0])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .output();
    }
}

struct DaemonFixture {
    directory: TempDir,
    child: Option<Child>,
    slice: String,
}

/// The default admission estimate (1500 MB) can never fit the 512 MiB
/// test slice (capacity ~435 MiB after headroom), so every run/gate in
/// these fixtures would be refused or wait forever. Earlier passes only
/// worked because the daemon did not yet resolve the nested test slice
/// (pre-SL-1) and fell back to host-wide metrics (pre-D98).
const FIXTURE_ADMISSION: &str = "[admission]\ndefault_estimate_mb = 64\n";

impl DaemonFixture {
    fn new(config: &str) -> Self {
        let directory = tempdir().unwrap();
        if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
            let systemd = PathBuf::from(runtime).join("systemd");
            if systemd.is_dir() {
                symlink(systemd, directory.path().join("systemd")).unwrap();
            }
        }
        // Private global config (D93): the slice name comes from this
        // trusted-global key only, never from a repository config/env.
        // `_`, not `-`, inside the unique part: systemd treats every `-` in a
        // slice name as a parent level, so a dashed suffix left one empty
        // per-run parent slice (`vvtest-p2-<pid>.slice`) active per run.
        let slice = format!("vvtest-p2gate-{}.slice", unique_suffix().replace('-', "_"));
        start_test_slice(&slice);
        let config_dir = directory.path().join("config/vivarium");
        fs::create_dir_all(&config_dir).unwrap();
        fs::write(
            config_dir.join("vivarium.toml"),
            format!("slice = \"{slice}\"\n{FIXTURE_ADMISSION}{config}"),
        )
        .unwrap();
        Self {
            directory,
            child: None,
            slice,
        }
    }

    fn slice_name(&self) -> &str {
        &self.slice
    }

    fn root(&self) -> &Path {
        self.directory.path()
    }

    fn cli(&self) -> Command {
        let mut cli = Command::new(env!("CARGO_BIN_EXE_vivarium"));
        cli.env("XDG_RUNTIME_DIR", self.root())
            .env("XDG_STATE_HOME", self.root().join("state"))
            .env("XDG_CONFIG_HOME", self.root().join("config"))
            .env_remove("VIVARIUM_AGENT_ID");
        cli
    }

    fn client(&self) -> anyhow::Result<Client> {
        Client::connect(&self.root().join("vivarium.sock"))
    }

    fn database(&self) -> Connection {
        let path = self.root().join("state/vivarium/vivarium.sqlite3");
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        db.busy_timeout(Duration::from_secs(1)).unwrap();
        db
    }

    fn start(&mut self) {
        self.child = Some(
            self.cli()
                .arg("daemon")
                .stdin(Stdio::null())
                .spawn()
                .unwrap(),
        );
        until(Duration::from_secs(5), || self.client().ok());
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            child.kill().unwrap();
            child.wait().unwrap();
        }
    }
}

impl Drop for DaemonFixture {
    fn drop(&mut self) {
        self.stop();
        stop_test_slice(&self.slice);
    }
}

fn until<T>(timeout: Duration, mut observe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = observe() {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "condition not observed in {timeout:?}"
        );
        std::thread::sleep(Duration::from_millis(40));
    }
}

fn successful(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
#[ignore = "requires a local Docker server and a cached image with /bin/sh"]
fn detached_docker_run_reserves_by_id_through_daemon_restart() {
    let image = std::env::var("VIVARIUM_TEST_DOCKER_IMAGE")
        .unwrap_or_else(|_| "redis:7.4.11-alpine".into());
    let mut fixture = DaemonFixture::new("[external.docker]\nreserve_mb=64\n");
    fixture.start();
    let container = format!("vvtest-p2dock-{}", unique_suffix());
    let _cleanup = DockerGuard(container.clone());
    let output = fixture
        .cli()
        .args([
            "gate",
            "--class",
            "build",
            "--",
            "docker",
            "run",
            "--detach",
            "--rm",
            "--pull=never",
            "--network=none",
            "--name",
            &container,
            "--label",
            "vvtest.p2realtest=1",
            "--entrypoint=/bin/sh",
            &image,
            "-c",
            "sleep 12",
        ])
        .output()
        .unwrap();
    let id = successful(output).trim().to_owned();
    assert_eq!(id.len(), 64);
    let db = fixture.database();
    let key = format!("docker:{id}");
    let reserved = || {
        db.query_row(
            "SELECT EXISTS (SELECT 1 FROM docker_reservations WHERE id = ?1)",
            [&key],
            |row| row.get::<_, bool>(0),
        )
        .unwrap()
    };
    until(Duration::from_secs(6), || {
        db.query_row(
            "SELECT json_extract(record, '$.kind.Container.usage')
             FROM docker_reservations WHERE id = ?1",
            [&key],
            |row| row.get::<_, Option<u64>>(0),
        )
        .ok()
        .flatten()
        .filter(|bytes| *bytes > 0)
    });
    fixture.stop();
    fixture.start();
    assert!(reserved());
    until(Duration::from_secs(18), || (!reserved()).then_some(()));
}

#[test]
#[ignore = "requires Docker Compose and a cached image with /bin/sh"]
fn detached_compose_run_is_discovered_by_project() {
    let image = std::env::var("VIVARIUM_TEST_DOCKER_IMAGE")
        .unwrap_or_else(|_| "redis:7.4.11-alpine".into());
    let mut fixture = DaemonFixture::new("[external.docker]\nreserve_mb=64\n");
    fs::write(
        fixture.root().join("compose.yaml"),
        format!(
            "services:\n  fixture:\n    image: {}\n    network_mode: none\n    entrypoint: [\"/bin/sh\", \"-c\"]\n    command: [\"sleep 8\"]\n",
            json!(image)
        ),
    )
    .unwrap();
    let project = format!(
        "vivarium-test-{}",
        fixture
            .root()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .trim_start_matches('.')
            .to_ascii_lowercase()
    );
    let _cleanup = DockerGuard(format!("{project}-fixture-1"));
    fixture.start();
    let output = fixture
        .cli()
        .current_dir(fixture.root())
        .args([
            "gate",
            "--class",
            "build",
            "--",
            "docker",
            "compose",
            "-p",
            &project,
            "-f",
            "compose.yaml",
            "run",
            "-d",
            "--rm",
            "--no-deps",
            "--pull=never",
            "fixture",
        ])
        .output()
        .unwrap();
    let id = successful(output).trim().to_owned();
    assert_eq!(id.len(), 64);
    let db = fixture.database();
    let key = format!("docker:{id}");
    let reserved = || {
        db.query_row(
            "SELECT EXISTS (SELECT 1 FROM docker_reservations WHERE id = ?1)",
            [&key],
            |row| row.get::<_, bool>(0),
        )
        .unwrap()
    };
    until(Duration::from_secs(5), || reserved().then_some(()));
    until(Duration::from_secs(12), || (!reserved()).then_some(()));
}

#[test]
#[ignore = "requires delegated cgroups, systemd --user, tmux, git and python3"]
fn delegated_build_releases_slot_and_recovers_parallel_lingering_children() {
    let mut fixture = DaemonFixture::new("");
    let launcher = fixture.root().join("launcher");
    let program = fixture.root().join("build.py");
    let direct = fixture.root().join("direct");
    let done = fixture.root().join("done");
    let release = fixture.root().join("release");
    fs::write(
        &program,
        r#"
import os, sys, time
from pathlib import Path

root = Path(sys.argv[1])
for index in range(2):
    if os.fork() == 0:
        os.setsid()
        allocation = bytearray(24 * 1024 * 1024)
        allocation[::4096] = b'x' * (len(allocation) // 4096)
        (root / ('child-' + str(index))).write_text(str(os.getpid()))
        for _ in range(500):
            if (root / 'release').exists():
                break
            time.sleep(0.02)
        os._exit(0)
(root / 'direct').write_text(str(os.getpid()))
os._exit(23)
"#,
    )
    .unwrap();
    fs::write(
        &launcher,
        format!(
            "#!/bin/sh\n'{}' gate --class build -- python3 '{}' '{}'\nprintf '%s' \"$?\" > '{}'\n",
            env!("CARGO_BIN_EXE_vivarium"),
            program.display(),
            fixture.root().display(),
            done.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
        fixture.root().join("config/vivarium/vivarium.toml"),
        format!(
            "slice = \"{}\"\n{FIXTURE_ADMISSION}[gate.build]\ntokens=1\n[agents.codex]\ncmd={}\n",
            fixture.slice_name(),
            json!(launcher)
        ),
    )
    .unwrap();
    let repo = fixture.root().join("repo");
    fs::create_dir(&repo).unwrap();
    successful(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .output()
            .unwrap(),
    );
    successful(
        Command::new("git")
            .args([
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "user.name=Fixture",
                "commit",
                "-qm",
                "initial",
                "--allow-empty",
            ])
            .current_dir(&repo)
            .output()
            .unwrap(),
    );

    fixture.start();
    let mut agent = fixture.client().unwrap();
    let doctor: Value = agent.call("doctor", json!({})).unwrap();
    assert_eq!(doctor["control"], "cgroup-v2", "{doctor}");
    let run: Value = agent
        .call(
            "run",
            json!({
                "agent":"codex","repo":repo,"priority":"interactive"
            }),
        )
        .unwrap();
    let group = until(Duration::from_secs(6), || {
        let direct_pid: u32 = fs::read_to_string(&direct).ok()?.parse().ok()?;
        if procfs::process(direct_pid).ok()?.is_some() {
            return None;
        }
        let observed = (0..2)
            .map(|index| {
                let pid = fs::read_to_string(fixture.root().join(format!("child-{index}")))
                    .ok()?
                    .parse()
                    .ok()?;
                procfs::evidence(pid).ok()??.cgroup
            })
            .collect::<Option<Vec<_>>>()?;
        assert_eq!(observed[0], observed[1]);
        Some(PathBuf::from(cgroup::MOUNT).join(observed[0].trim_start_matches('/')))
    });
    assert!(
        group.to_string_lossy().contains("/workload/builds/build-"),
        "unexpected group {}",
        group.display()
    );
    until(Duration::from_secs(5), || {
        fs::read_to_string(&done).ok().filter(|s| s == "23")
    });
    let id = run["id"].as_str().unwrap();
    let status = || {
        let mut client = fixture.client().ok()?;
        let agents: Vec<Value> = client.call("ls", json!({})).ok()?;
        agents.into_iter().find(|agent| agent["id"] == id)
    };
    let lingering = until(Duration::from_secs(5), || {
        status().filter(|agent| {
            agent["lingering_build_count"] == 1
                && agent["lingering_build_memory_mb"]
                    .as_u64()
                    .is_some_and(|mb| mb >= 48)
        })
    });
    assert_eq!(lingering["lingering_build_count"], 1);
    assert!(group.exists());

    fixture.stop();
    fixture.start();
    let recovered = until(Duration::from_secs(5), || {
        let mut client = fixture.client().ok()?;
        let agents: Vec<Value> = client.call("ls", json!({})).ok()?;
        agents
            .into_iter()
            .find(|agent| agent["id"] == id && agent["lingering_build_count"] == 1)
    });
    assert!(recovered["lingering_build_memory_mb"].as_u64().unwrap() >= 48);

    let mut second = fixture.client().unwrap();
    let acquire: Value = second
        .call(
            "gate.acquire",
            json!({
                "class":"build","argv":["/bin/true"],"cwd":fixture.root()
            }),
        )
        .unwrap();
    assert_eq!(acquire["status"], "granted");
    let _: Value = second.call("gate.finish", json!({})).unwrap();
    fs::write(&release, "").unwrap();
    until(Duration::from_secs(5), || (!group.exists()).then_some(()));

    let db = fixture.database();
    let (peak, cpu, memory_source, cpu_source): (u64, u64, String, String) =
        until(Duration::from_secs(5), || {
            db.query_row(
                "SELECT peak_bytes, cpu_usec, memory_source, cpu_source FROM history
             WHERE signature LIKE '%build.py%'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .ok()
        });
    assert!(peak >= 48 * 1024 * 1024, "peak {peak}");
    assert!(cpu > 0);
    assert_eq!(
        (memory_source.as_str(), cpu_source.as_str()),
        ("cgroup", "cgroup")
    );
    let scope = format!("agent-{id}.scope");
    until(Duration::from_secs(5), || {
        Command::new("systemctl")
            .args(["--user", "is-active", "--quiet", &scope])
            .status()
            .ok()
            .filter(|status| !status.success())
    });
}
