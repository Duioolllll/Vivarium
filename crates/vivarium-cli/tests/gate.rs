use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::Command;
use std::thread;

use serde_json::{json, Value};
use tempfile::tempdir;

const SHIM: &str = r#"#!/bin/sh
exec '/opt/vivar'"'"'ium/vivarium' __shim --config '/run/config' --agent 'agent' --name 'cargo' -- '/usr/bin/cargo' "$@"
"#;

fn write_executable(path: &Path, contents: &str) {
    fs::write(path, contents).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn times_out_with_exit_75_queue_position_and_no_command_execution() {
    let directory = tempdir().unwrap();
    let socket = directory.path().join("vivarium.sock");
    let marker = directory.path().join("ran");
    let listener = UnixListener::bind(socket).unwrap();
    let daemon = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        for method in ["gate.acquire", "gate.poll"] {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], method);
            let status = if method == "gate.acquire" {
                "waiting"
            } else {
                "timed_out"
            };
            writeln!(
                stream,
                "{}",
                json!({
                    "jsonrpc":"2.0","id":request["id"],"result":{"status":status,"position":3,
                    "stderr":"vivarium: timed out waiting for memory. Run the same command again to keep your place in line (currently #3)."}
                })
            )
            .unwrap();
        }
    });
    let output = Command::new(env!("CARGO_BIN_EXE_vivarium"))
        .env("XDG_RUNTIME_DIR", directory.path())
        .env_remove("VIVARIUM_AGENT_ID")
        .args(["gate", "--class", "build", "--", "touch"])
        .arg(&marker)
        .output()
        .unwrap();
    daemon.join().unwrap();
    assert_eq!(output.status.code(), Some(75));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("keep your place in line (currently #3)"));
    assert!(!marker.exists());
}

#[test]
fn gate_skips_the_canonical_shim_directory_and_shims_elsewhere() {
    let directory = tempdir().unwrap();
    let runtime = directory.path().join("run");
    let aliased_runtime = directory.path().join("run-link");
    let shims = runtime.join("vivarium/shims/agent");
    let copied_shims = directory.path().join("copied-shims");
    let bin = directory.path().join("bin");
    for dir in [&shims, &copied_shims, &bin] {
        fs::create_dir_all(dir).unwrap();
    }
    symlink(&runtime, &aliased_runtime).unwrap();
    // A plain executable isolates directory filtering from script detection.
    write_executable(&shims.join("cargo"), "#!/bin/sh\nexit 99\n");
    write_executable(&copied_shims.join("cargo"), SHIM);
    let original = bin.join("cargo");
    write_executable(&original, "#!/bin/sh\nprintf '%s\\n' \"$1\"\n");

    let listener = UnixListener::bind(runtime.join("vivarium.sock")).unwrap();
    let daemon = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        for method in ["gate.acquire", "gate.finish"] {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], method);
            if method == "gate.acquire" {
                assert_eq!(request["params"]["argv"], json!([original, "test"]));
            }
            writeln!(
                stream,
                "{}",
                json!({"jsonrpc":"2.0","id":request["id"],"result":{"status":"granted"}})
            )
            .unwrap();
        }
    });
    let search_path = std::env::join_paths([
        directory.path().join("missing"),
        shims.canonicalize().unwrap(),
        copied_shims,
        bin,
    ])
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_vivarium"))
        .env("XDG_RUNTIME_DIR", aliased_runtime)
        .env("PATH", search_path)
        .env_remove("VIVARIUM_AGENT_ID")
        .args(["gate", "--class", "build", "--", "cargo", "test"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    daemon.join().unwrap();
    assert_eq!(output.stdout, b"test\n");
}

#[test]
fn gate_rejects_an_explicit_path_to_a_shim() {
    let directory = tempdir().unwrap();
    let shim = directory.path().join("cargo");
    write_executable(&shim, SHIM);
    let output = Command::new(env!("CARGO_BIN_EXE_vivarium"))
        .env("XDG_RUNTIME_DIR", directory.path())
        .args(["gate", "--class", "build", "--"])
        .arg(&shim)
        .arg("test")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("cannot gate a Vivarium shim directly")
    );
}

#[test]
fn fallback_waits_for_same_group_background_children() {
    let directory = tempdir().unwrap();
    let marker = directory.path().join("background-completed");
    let completed = marker.clone();
    let listener = UnixListener::bind(directory.path().join("vivarium.sock")).unwrap();
    let daemon = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        for method in ["gate.acquire", "gate.finish"] {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], method);
            if method == "gate.finish" {
                assert!(completed.exists());
                assert_eq!(request["params"]["sample"]["memory_source"], "wait4");
                assert_eq!(request["params"]["sample"]["cpu_source"], "wait4");
            }
            writeln!(
                stream,
                "{}",
                json!({"jsonrpc":"2.0","id":request["id"],"result":{"status":"granted"}})
            )
            .unwrap();
        }
    });
    let status = Command::new(env!("CARGO_BIN_EXE_vivarium"))
        .env("XDG_RUNTIME_DIR", directory.path())
        .env_remove("VIVARIUM_AGENT_ID")
        .args(["gate", "--class", "build", "--", "/bin/sh", "-c"])
        .arg(r#"(sleep 0.25; touch "$1") & exit 23"#)
        .arg("shell")
        .arg(marker)
        .status()
        .unwrap();
    daemon.join().unwrap();
    assert_eq!(status.code(), Some(23));
}

#[test]
fn busy_acquire_reconnects_and_busy_poll_keeps_the_queued_connection() {
    let directory = tempdir().unwrap();
    let listener = UnixListener::bind(directory.path().join("vivarium.sock")).unwrap();
    let daemon = thread::spawn(move || {
        for replies in [
            &[("gate.acquire", None)][..],
            &[
                (
                    "gate.acquire",
                    Some(json!({"status":"waiting","position":2})),
                ),
                ("gate.poll", None),
                ("gate.poll", Some(json!({"status":"granted"}))),
                ("gate.finish", Some(json!({"ok":true}))),
            ],
        ] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            for (method, result) in replies {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(&request["method"], method);
                let mut response = json!({"jsonrpc":"2.0","id":request["id"]});
                if let Some(result) = result {
                    response["result"] = result.clone();
                } else {
                    response["error"] =
                        json!({"code":-32001,"message":"vivarium daemon is busy, retry"});
                }
                writeln!(stream, "{response}").unwrap();
            }
        }
    });
    let output = Command::new(env!("CARGO_BIN_EXE_vivarium"))
        .env("XDG_RUNTIME_DIR", directory.path())
        .env_remove("VIVARIUM_AGENT_ID")
        .args(["gate", "--class", "build", "--", "/bin/true"])
        .output()
        .unwrap();
    daemon.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("currently #2"));
}
