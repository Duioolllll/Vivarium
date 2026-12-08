use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::process::Command;
use std::thread;

use serde_json::{json, Value};
use tempfile::tempdir;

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
