use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::process::Command;
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};
use tempfile::tempdir;
use vivarium_core::MIB;

#[test]
fn run_and_resume_print_capacity_rejections_and_exit_one() {
    const MESSAGE: &str = "Reservation of 3000.00 MiB exceeds admission capacity of 2176.00 MiB. Lower memory_reserve_mb, raise the cgroup memory limit, or reduce headroom.";

    let directory = tempdir().unwrap();
    let listener = UnixListener::bind(directory.path().join("vivarium.sock")).unwrap();
    let server = thread::spawn(move || {
        for method in ["run", "resume"] {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut frame = String::new();
            BufReader::new(&stream).read_line(&mut frame).unwrap();
            let request: Value = serde_json::from_str(&frame).unwrap();
            assert_eq!(request["method"], method);
            if method == "run" {
                assert_eq!(request["params"]["memory_reserve_bytes"], 3000 * MIB);
            } else {
                assert_eq!(request["params"]["id"], "agent");
            }
            writeln!(
                stream,
                "{}",
                json!({
                    "jsonrpc": "2.0",
                    "id": request["id"],
                    "error": {"code": -32000, "message": MESSAGE}
                })
            )
            .unwrap();
        }
    });

    for args in [
        &["run", "codex", "--memory-reserve", "3000"][..],
        &["resume", "agent"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_vivarium"))
            .env("XDG_RUNTIME_DIR", directory.path())
            .env("XDG_CONFIG_HOME", directory.path())
            .env("XDG_STATE_HOME", directory.path())
            .current_dir(directory.path())
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            format!("vivarium: {MESSAGE}\n")
        );
    }
    server.join().unwrap();
}
