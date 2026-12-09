use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const VIVARIUM: &str = env!("CARGO_BIN_EXE_vivarium");

struct Home(tempfile::TempDir);

impl Home {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for name in ["bin", "runtime", "repo"] {
            fs::create_dir(dir.path().join(name)).unwrap();
        }
        let home = Self(dir);
        home.script("codex", "exit 99");
        // Isolate systemd even on hosts whose PID 1 is systemd.
        home.script("systemctl", "exit 1");
        home
    }

    fn script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.0.path().join("bin").join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    fn command(&self, args: &[&str]) -> Command {
        let home = self.0.path();
        let mut command = Command::new(VIVARIUM);
        command
            .args(args)
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_RUNTIME_DIR", home.join("runtime"))
            .env("XDG_STATE_HOME", home.join("state"))
            .env("PATH", home.join("bin"))
            .env("TEST_REPO", home.join("repo"))
            .env_remove("VISUAL")
            .env_remove("EDITOR")
            .current_dir(home.join("repo"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn config(&self) -> PathBuf {
        self.0.path().join("config/vivarium/vivarium.toml")
    }
}

fn timed(command: &mut Command) -> Output {
    let start = Instant::now();
    let mut child = command.spawn().unwrap();
    drop(child.stdin.take());
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() >= Duration::from_secs(5) {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("vivarium exceeded its five-second deadline");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
}

fn text(output: &[u8]) -> &str {
    std::str::from_utf8(output).unwrap()
}

#[test]
fn noninteractive_requires_consent_and_dry_run_never_saves() {
    let home = Home::new();
    let init = ["init", "--non-interactive", "--policy", "balanced"];
    let no = timed(&mut home.command(&init));
    assert_eq!(no.status.code(), Some(2));
    assert!(text(&no.stdout).contains("[agents.codex]"));
    assert!(text(&no.stderr).contains("--yes"));
    assert!(!home.config().exists());

    let dry = timed(
        home.command(&init)
            .args(["--dry-run", "--yes", "--start-daemon"]),
    );
    assert!(dry.status.success(), "{:?}", dry);
    assert!(text(&dry.stdout).contains("[gate.build]"));
    assert!(!home.config().exists());
    let dry_no = timed(home.command(&init).arg("--dry-run"));
    assert_eq!(dry_no.status.code(), Some(2));
    assert!(text(&dry_no.stdout).contains("[admission]"));
    assert!(!home.config().exists());
}

#[test]
fn redirecting_stdin_enables_noninteractive_and_rerun_keeps_the_file() {
    let home = Home::new();
    let options = [
        "init",
        "--policy",
        "balanced",
        "--agents",
        "codex,claude",
        "--yes",
        "--start-daemon",
    ];
    let first = timed(&mut home.command(&options));
    assert!(first.status.success(), "{first:?}");
    assert!(text(&first.stdout).contains("Start the daemon manually"));
    assert!(text(&first.stdout).contains("without memory.max"));
    let config = home.config();
    let contents = fs::read_to_string(&config).unwrap();
    assert!(contents.contains("[agents.claude]"));
    let inode = fs::metadata(&config).unwrap().ino();
    let second = timed(&mut home.command(&options));
    assert!(second.status.success(), "{second:?}");
    assert!(text(&second.stdout).contains("unchanged"));
    assert_eq!(fs::metadata(&config).unwrap().ino(), inode);
    assert_eq!(fs::read_to_string(&config).unwrap(), contents);
    assert_eq!(fs::read_dir(config.parent().unwrap()).unwrap().count(), 1);
    assert!(!home.0.path().join("config/systemd").exists());
}

#[test]
fn stalled_external_probes_are_bounded_with_closed_stdin() {
    let home = Home::new();
    for tool in ["systemctl", "git", "tmux"] {
        home.script(tool, "exec /bin/sleep 20");
    }
    let runtime = home.0.path().join("runtime/systemd");
    fs::create_dir(&runtime).unwrap();
    fs::write(runtime.join("private"), "").unwrap();
    let mut command = home.command(&[
        "init",
        "--policy",
        "conservative",
        "--yes",
        "--start-daemon",
    ]);
    let result = timed(command.stdin(Stdio::piped()));
    assert!(result.status.success(), "{result:?}");
    assert!(text(&result.stdout).contains("Start the daemon manually"));
}

#[test]
fn config_uses_the_repo_root_and_refuses_a_noninteractive_edit() {
    let home = Home::new();
    home.script("git", r#"printf '%s\n' "$TEST_REPO""#);
    let repo = home.0.path().join("repo");
    let nested = repo.join("subdir");
    fs::create_dir(&nested).unwrap();
    fs::create_dir(repo.join(".vivarium")).unwrap();
    fs::write(
        repo.join(".vivarium/vivarium.toml"),
        "gate.build.max_wait_s = 2\n",
    )
    .unwrap();
    let config = home.config();
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&config, "[admission]\nheadroom = 0.25\nmax_agents = 10\n").unwrap();
    let output = timed(home.command(&["config"]).current_dir(nested));
    assert!(output.status.success(), "{output:?}");
    for line in [
        "headroom = 0.25 # global",
        "max_agents = 10 # global",
        "max_wait_s = 2 # repo",
        "backfill_limit = 3 # default",
    ] {
        assert!(text(&output.stdout).contains(line), "{output:?}");
    }
    let editor = home.script("editor", "exec /bin/sleep 20");
    let edit = timed(home.command(&["config", "--edit"]).env("EDITOR", editor));
    assert_eq!(edit.status.code(), Some(2));
    assert!(text(&edit.stderr).contains("requires an interactive terminal"));
}

#[test]
fn shortened_repo_gate_timeout_returns_tempfail_without_starting_the_command() {
    use serde_json::{json, Value};
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;

    let home = Home::new();
    home.script("git", r#"printf '%s\n' "$TEST_REPO""#);
    home.script("gated-command", "echo ran > \"$TEST_REPO/ran\"");
    let repo = home.0.path().join("repo");
    fs::create_dir(repo.join(".vivarium")).unwrap();
    let config = repo.join(".vivarium/vivarium.toml");
    fs::write(&config, "gate.build.max_wait_s = 0").unwrap();
    let gate = || home.command(&["gate", "--class", "build", "--", "gated-command"]);
    let output = timed(&mut gate());
    assert!(!output.status.success());
    assert!(text(&output.stderr).contains("gate.build.max_wait_s"));
    assert!(!repo.join("ran").exists());

    fs::write(config, "gate.build.max_wait_s = 1").unwrap();
    let socket = home.0.path().join("runtime/vivarium.sock");
    let listener = UnixListener::bind(socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let server = std::thread::spawn(move || {
        let start = Instant::now();
        let (mut stream, _) = loop {
            match listener.accept() {
                Ok(connection) => break connection,
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock
                        && start.elapsed() < Duration::from_secs(3) =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("gate client did not connect: {error}"),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        for (method, result) in [
            ("gate.acquire", json!({"status": "waiting", "position": 1})),
            (
                "gate.poll",
                json!({"status": "timed_out", "stderr": "gate timed out"}),
            ),
        ] {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], method);
            writeln!(
                stream,
                "{}",
                json!({"jsonrpc":"2.0", "id":request["id"], "result":result})
            )
            .unwrap();
        }
    });
    let output = timed(&mut gate());
    server.join().unwrap();
    assert_eq!(output.status.code(), Some(vivarium_daemon::GATE_TEMPFAIL));
    assert!(text(&output.stderr).contains("gate timed out"));
    assert!(!repo.join("ran").exists());
}

fn pty() -> (fs::File, fs::File) {
    use std::os::fd::FromRawFd;
    let mut master = -1;
    let mut slave = -1;
    // SAFETY: openpty writes descriptors to two valid pointers. Null optional pointers request defaults.
    let status = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    assert_eq!(status, 0, "{}", io::Error::last_os_error());
    // SAFETY: openpty succeeded and returned two owned descriptors.
    unsafe { (fs::File::from_raw_fd(master), fs::File::from_raw_fd(slave)) }
}

#[test]
fn interactive_edit_uses_editor_and_invalid_edits_can_be_aborted() {
    let home = Home::new();
    let path = home.config();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let original = "[admission]\nmax_agents = 1\n";
    fs::write(&path, original).unwrap();
    for (written, expected) in [(0, original), (2, "[admission]\nmax_agents = 2\n")] {
        let editor = home.script(
            "editor",
            &format!("printf '[admission]\\nmax_agents = {written}\\n' > \"$1\""),
        );
        let (mut master, slave) = pty();
        master.write_all(b"n\n").unwrap();
        let result = timed(
            home.command(&["config", "--edit"])
                .env("EDITOR", editor)
                .stdin(Stdio::from(slave.try_clone().unwrap()))
                .stdout(Stdio::from(slave)),
        );
        assert!(result.status.success(), "{result:?}");
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
    }
}

#[test]
fn init_preserves_existing_config_until_approved_and_backs_it_up() {
    let home = Home::new();
    let path = home.config();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let original = "[pressure.memory]\nthrottle_max_s = 9\n";
    fs::write(&path, original).unwrap();
    let args = ["init", "--policy", "balanced"];
    let proposed = timed(&mut home.command(&args));
    assert_eq!(proposed.status.code(), Some(2));
    assert!(text(&proposed.stdout).contains("throttle_max_s = 9"));
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    let accepted = timed(home.command(&args).arg("--yes"));
    assert!(accepted.status.success(), "{accepted:?}");
    let contents = fs::read_to_string(&path).unwrap();
    assert!(contents.contains("throttle_max_s = 9"));
    let backup = find_backup(path.parent().unwrap());
    assert_eq!(fs::read_to_string(backup).unwrap(), original);
}

fn find_backup(path: &Path) -> PathBuf {
    fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|entry| {
            entry
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("vivarium.toml.bak-")
        })
        .expect("expected UTC backup")
}

#[test]
fn noninteractive_init_and_config_reject_fifos_and_symlinks() {
    use rustix::fs::{mkfifoat, Mode, CWD};
    use std::os::unix::fs::symlink;

    let home = Home::new();
    let path = home.config();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    mkfifoat(CWD, &path, Mode::RUSR | Mode::WUSR).unwrap();
    for args in [&["config"][..], &["init", "--policy", "balanced", "--yes"]] {
        let output = timed(&mut home.command(args));
        assert!(!output.status.success(), "{output:?}");
        assert!(text(&output.stderr).contains("not a regular file"));
    }

    fs::remove_file(&path).unwrap();
    let real = home.0.path().join("elsewhere.toml");
    fs::write(&real, "[admission]\nmax_agents = 2\n").unwrap();
    symlink(&real, &path).unwrap();
    for args in [&["config"][..], &["init", "--policy", "balanced", "--yes"]] {
        let output = timed(&mut home.command(args));
        assert!(!output.status.success(), "{output:?}");
        assert!(text(&output.stderr).contains("could not read"));
    }
    assert!(path.symlink_metadata().unwrap().is_symlink());
    assert_eq!(
        fs::read_to_string(real).unwrap(),
        "[admission]\nmax_agents = 2\n"
    );
}

#[test]
fn accepts_a_user_owned_config_home_symlink() {
    let home = Home::new();
    let real = home.0.path().join("real-config-home");
    fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, home.0.path().join("config")).unwrap();
    let output = timed(&mut home.command(&["init", "--policy", "balanced", "--yes"]));
    assert!(output.status.success(), "{output:?}");
    assert!(real.join("vivarium/vivarium.toml").is_file());
}

#[test]
fn noninteractive_systemd_replacement_requires_the_separate_flag() {
    let home = Home::new();
    let runtime = home.0.path().join("runtime/systemd");
    fs::create_dir(&runtime).unwrap();
    fs::write(runtime.join("private"), "").unwrap();
    let config = home.0.path().join("config/systemd/user");
    fs::create_dir_all(&config).unwrap();
    let unit = config.join("vivarium.service");
    let custom = "[Service]\nExecStart=/custom/daemon\n";
    fs::write(&unit, custom).unwrap();
    home.script(
        "systemctl",
        r#"
case "$*" in
    *is-system-running*) printf 'running\n' ;;
    *LoadState,UnitFileState,ActiveState*) printf 'LoadState=loaded\nUnitFileState=disabled\nActiveState=inactive\n' ;;
    *'enable --now'*) /bin/cp "$XDG_CONFIG_HOME/systemd/user/vivarium.service" "$HOME/unit-at-start"; exit 1 ;;
esac
"#,
    );
    for replace in [false, true] {
        let mut command =
            home.command(&["init", "--policy", "balanced", "--yes", "--start-daemon"]);
        if replace {
            command.arg("--replace-unit");
        }
        let output = timed(&mut command);
        assert!(!output.status.success(), "{output:?}");
        assert!(
            text(&output.stderr).contains("systemctl --user enable failed"),
            "{output:?}"
        );
        let at_start = fs::read_to_string(home.0.path().join("unit-at-start")).unwrap();
        if replace {
            assert_eq!(at_start, include_str!("../systemd/vivarium.service"));
            for directive in [
                "StartLimitIntervalSec=60s",
                "StartLimitBurst=5",
                "Delegate=yes",
                "KillMode=process",
                "Restart=on-failure",
                "RestartSec=2s",
            ] {
                assert!(
                    at_start.lines().any(|line| line == directive),
                    "{directive}"
                );
            }
        } else {
            assert_eq!(at_start, custom);
        }
        assert_eq!(fs::read_to_string(&unit).unwrap(), custom);
    }
}
