//! Integration tests for the vivarium-mock-agent binary.
//!
//! Every run uses a private `--state-dir` under a temp dir (test isolation,
//! D78) and never touches any real Vivarium state. Memory allocations in
//! these tests stay <= 8 MiB (limit: 64 MiB).

use std::fs;
use std::io::Write;
use std::os::unix::io::FromRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_vivarium-mock-agent")
}

const MOCK_ENVS: &[&str] = &[
    "VIVARIUM_MOCK_PROTOCOL",
    "VIVARIUM_MOCK_MODEL_CALLS",
    "VIVARIUM_MOCK_SESSION_ID",
    "VIVARIUM_MOCK_RESUME",
    "VIVARIUM_MOCK_CONTINUE",
    "VIVARIUM_MOCK_STATE_DIR",
    "VIVARIUM_MOCK_PROMPT",
    "VIVARIUM_MOCK_STDIN_PROMPT",
    "VIVARIUM_MOCK_NO_STDIN",
    "VIVARIUM_MOCK_INPUT_FORMAT",
    "VIVARIUM_MOCK_TTY",
    "VIVARIUM_MOCK_EXIT_CODE",
    "VIVARIUM_MOCK_SIGNAL",
    "VIVARIUM_MOCK_HANG",
    "VIVARIUM_MOCK_IGNORE_SIGTERM",
    "VIVARIUM_MOCK_CRASH_AFTER_MS",
    "VIVARIUM_MOCK_STDOUT_BYTES",
    "VIVARIUM_MOCK_SLOW_OUTPUT",
    "VIVARIUM_MOCK_SLOW_OUTPUT_MS",
    "VIVARIUM_MOCK_ALLOC_MB",
    "VIVARIUM_MOCK_ALLOC_STEP_MB",
    "VIVARIUM_MOCK_STEP_MS",
    "VIVARIUM_MOCK_RECLAIMABLE_MB",
    "VIVARIUM_MOCK_HOLD_MS",
    "VIVARIUM_MOCK_SPAWN_CHILDREN",
];

struct TempState {
    dir: PathBuf,
}

impl TempState {
    fn new(label: &str) -> TempState {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "vivarium-mock-it-{label}-{}-{n}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp state dir");
        TempState { dir }
    }

    fn path(&self) -> &Path {
        &self.dir
    }

    fn session_file(&self, id: &str) -> PathBuf {
        self.dir.join("sessions").join(format!("{id}.json"))
    }

    fn reclaimable_files(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Ok(entries) = fs::read_dir(&self.dir) {
            for e in entries.flatten() {
                let name = e.file_name();
                if let Some(n) = name.to_str() {
                    if n.starts_with("reclaimable-") && n.ends_with(".tmp") {
                        out.push(e.path());
                    }
                }
            }
        }
        out.sort();
        out
    }
}

impl Drop for TempState {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

struct RunCfg<'a> {
    args: &'a [&'a str],
    stdin: Option<&'a [u8]>,
    envs: &'a [(&'a str, &'a str)],
    state_dir: bool, // pass --state-dir <temp> unless the test sets env itself
}

/// Run the binary to completion with captured output.
fn run(state: &TempState, cfg: RunCfg) -> Output {
    let mut cmd = Command::new(bin());
    for key in MOCK_ENVS {
        cmd.env_remove(key);
    }
    for (k, v) in cfg.envs {
        cmd.env(k, v);
    }
    if cfg.state_dir {
        cmd.arg("--state-dir").arg(state.path());
    }
    cmd.args(cfg.args);
    match cfg.stdin {
        Some(bytes) => {
            cmd.stdin(Stdio::piped());
            let mut child = cmd
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn mock");
            // A mock that does not read stdin (e.g. --no-stdin) may exit
            // before the write lands; EPIPE then is expected, not a failure.
            match child.stdin.take().expect("stdin").write_all(bytes) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => {}
                Err(err) => panic!("write stdin: {err}"),
            }
            child.wait_with_output().expect("wait mock")
        }
        None => cmd.stdin(Stdio::null()).output().expect("run mock"),
    }
}

fn spawn(state: &TempState, cfg: RunCfg) -> Child {
    let mut cmd = Command::new(bin());
    for key in MOCK_ENVS {
        cmd.env_remove(key);
    }
    for (k, v) in cfg.envs {
        cmd.env(k, v);
    }
    if cfg.state_dir {
        cmd.arg("--state-dir").arg(state.path());
    }
    cmd.args(cfg.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mock")
}

/// Wait up to `timeout_ms`; on timeout SIGKILL and return None.
fn wait_timeout(child: &mut Child, timeout_ms: u64) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        match child.try_wait().expect("try_wait") {
            Some(status) => return Some(status),
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

fn kill_pid(pid: u32, sig: i32) {
    unsafe {
        libc::kill(pid as i32, sig);
    }
}

fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid as i32, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn wait_pid_gone(pid: u32, timeout_ms: u64) -> bool {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        if !pid_alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    !pid_alive(pid)
}

/// Direct children of `ppid`, scanned from /proc.
fn children_of(ppid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let rd = match fs::read_dir("/proc") {
        Ok(r) => r,
        Err(_) => return out,
    };
    for entry in rd.flatten() {
        let name = entry.file_name();
        let name = match name.to_str() {
            Some(n) => n,
            None => continue,
        };
        let pid: u32 = match name.parse() {
            Ok(p) => p,
            Err(_) => continue,
        };
        let stat = match fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(s) => s,
            Err(_) => continue,
        };
        let after = match stat.rfind(')') {
            Some(idx) => &stat[idx + 2..],
            None => continue,
        };
        let fields: Vec<&str> = after.split_whitespace().collect();
        // after comm: state ppid ...
        if fields.len() >= 2 {
            if let Ok(parent) = fields[1].parse::<u32>() {
                if parent == ppid {
                    out.push(pid);
                }
            }
        }
    }
    out.sort();
    out
}

fn stdout_str(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr_str(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn json_lines(text: &str) -> Vec<Value> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("bad JSON line {l:?}: {e}")))
        .collect()
}

fn exit_code(out: &Output) -> i32 {
    out.status
        .code()
        .expect("process exited by code, not signal")
}

/// Independent re-implementation of the documented --stdout-bytes pattern
/// + FNV-1a64, written from the crate documentation (not shared code).
fn expected_pattern(n: usize) -> Vec<u8> {
    let mut state: u32 = 0x1234_5678;
    let mut v = Vec::with_capacity(n);
    for _ in 0..n {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        v.push((state >> 24) as u8);
    }
    v
}

fn fnv1a64(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

#[test]
fn version_output() {
    let state = TempState::new("ver");
    let out = run(
        &state,
        RunCfg {
            args: &["--version"],
            stdin: None,
            envs: &[],
            state_dir: false,
        },
    );
    assert_eq!(exit_code(&out), 0);
    assert!(
        stdout_str(&out).contains("vivarium-mock-agent"),
        "{}",
        stdout_str(&out)
    );
}

#[test]
fn help_lists_flags() {
    let state = TempState::new("help");
    let out = run(
        &state,
        RunCfg {
            args: &["--help"],
            stdin: None,
            envs: &[],
            state_dir: false,
        },
    );
    assert_eq!(exit_code(&out), 0);
    let text = stdout_str(&out);
    for needle in [
        "--protocol",
        "--model-calls",
        "--stdout-bytes",
        "--spawn-children",
        "--reclaimable-mb",
        "--alloc-step-mb",
    ] {
        assert!(text.contains(needle), "help missing {needle}:\n{text}");
    }
}

#[test]
fn plain_default_sequence() {
    let state = TempState::new("plain");
    let out = run(
        &state,
        RunCfg {
            args: &["--model-calls", "2", "--session-id", "s-plain", "fix", "it"],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out), 0, "{}", stderr_str(&out));
    let text = stdout_str(&out);
    assert!(
        text.contains("session: s-plain resumed=false prior_turns=0 turn=1"),
        "{text}"
    );
    assert!(text.contains("prompt: fix it"), "{text}");
    assert!(
        text.contains("model-call: 1/2 input_tokens=100 output_tokens=50 total_tokens=150"),
        "{text}"
    );
    assert!(
        text.contains("model-call: 2/2 input_tokens=200 output_tokens=100 total_tokens=300"),
        "{text}"
    );
    assert!(
        text.contains("usage: model_calls=2 input_tokens=200 output_tokens=100 total_tokens=300"),
        "{text}"
    );
    assert!(text.contains("result: mock response 2"), "{text}");
    assert!(text.contains("turn: completed"), "{text}");
}

#[test]
fn codex_jsonl_sequence_and_usage() {
    let state = TempState::new("codex");
    let out = run(
        &state,
        RunCfg {
            args: &[
                "--protocol",
                "codex-jsonl",
                "--model-calls",
                "3",
                "--session-id",
                "s-codex",
            ],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out), 0, "{}", stderr_str(&out));
    let events = json_lines(&stdout_str(&out));
    assert_eq!(events[0]["type"], "thread.started");
    assert_eq!(events[0]["thread_id"], "s-codex");
    assert_eq!(events[1]["type"], "turn.started");
    let completed: Vec<&Value> = events
        .iter()
        .filter(|e| e["type"] == "item.completed")
        .collect();
    assert_eq!(completed.len(), 3, "call counting");
    assert_eq!(completed[0]["model_call_index"], 1);
    assert_eq!(completed[2]["usage"]["input_tokens"], 300);
    let last = events.last().unwrap();
    assert_eq!(last["type"], "turn.completed");
    assert_eq!(last["usage"]["model_calls"], 3);
    assert_eq!(last["usage"]["total_tokens"], 450);
    assert_eq!(last["thread_id"], "s-codex");
}

#[test]
fn claude_stream_json_sequence() {
    let state = TempState::new("claude");
    let out = run(
        &state,
        RunCfg {
            args: &[
                "--protocol",
                "claude-stream-json",
                "--model-calls",
                "2",
                "--session-id",
                "s-claude",
            ],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out), 0, "{}", stderr_str(&out));
    let events = json_lines(&stdout_str(&out));
    assert_eq!(events[0]["type"], "system");
    assert_eq!(events[0]["subtype"], "init");
    assert_eq!(events[0]["session_id"], "s-claude");
    let caps = events[0]["capabilities"].as_array().expect("capabilities");
    assert!(
        caps.iter().any(|c| c == "interrupt_receipt_v1"),
        "providers-a §2.5"
    );
    let assistants: Vec<&Value> = events.iter().filter(|e| e["type"] == "assistant").collect();
    assert_eq!(assistants.len(), 2);
    assert_eq!(
        assistants[1]["message"]["content"][0]["text"],
        "mock response 2"
    );
    let last = events.last().unwrap();
    assert_eq!(last["type"], "result");
    assert_eq!(last["subtype"], "success");
    assert_eq!(last["session_id"], "s-claude");
    assert_eq!(last["result"], "mock response 2");
    assert_eq!(last["usage"]["model_calls"], 2);
}

#[test]
fn opencode_json_sequence() {
    let state = TempState::new("opencode");
    let out = run(
        &state,
        RunCfg {
            args: &[
                "--protocol",
                "opencode-json",
                "--model-calls",
                "2",
                "--session-id",
                "s-oc",
            ],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out), 0, "{}", stderr_str(&out));
    let events = json_lines(&stdout_str(&out));
    assert!(
        events.iter().all(|e| e["sessionID"] == "s-oc"),
        "sessionID spelling (providers-a §4.5)"
    );
    let messages: Vec<&Value> = events.iter().filter(|e| e["type"] == "message").collect();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["part"]["text"], "mock response 1");
    assert_eq!(messages[1]["model_call_index"], 2);
    let last = events.last().unwrap();
    assert_eq!(last["type"], "session.idle");
    assert_eq!(last["usage"]["model_calls"], 2);
}

#[test]
fn gemini_json_sequence() {
    let state = TempState::new("gemini");
    let out = run(
        &state,
        RunCfg {
            args: &[
                "--protocol",
                "gemini-json",
                "--model-calls",
                "2",
                "--session-id",
                "s-gem",
            ],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out), 0, "{}", stderr_str(&out));
    let events = json_lines(&stdout_str(&out));
    assert_eq!(events[0]["type"], "init");
    assert_eq!(events[0]["session_id"], "s-gem");
    let messages: Vec<&Value> = events.iter().filter(|e| e["type"] == "message").collect();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1]["content"], "mock response 2");
    let last = events.last().unwrap();
    assert_eq!(last["type"], "result");
    assert_eq!(last["response"], "mock response 2");
    assert_eq!(last["stats"]["model_calls"], 2);
    assert_eq!(last["stats"]["input_tokens"], 200);
}

#[test]
fn zero_model_calls_edge() {
    let state = TempState::new("zero");
    let out = run(
        &state,
        RunCfg {
            args: &[
                "--protocol",
                "codex-jsonl",
                "--model-calls",
                "0",
                "--session-id",
                "s-zero",
            ],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out), 0);
    let events = json_lines(&stdout_str(&out));
    assert_eq!(
        events.len(),
        3,
        "thread.started, turn.started, turn.completed: {events:?}"
    );
    assert_eq!(events.last().unwrap()["usage"]["model_calls"], 0);
    assert_eq!(events.last().unwrap()["usage"]["total_tokens"], 0);

    let out = run(
        &state,
        RunCfg {
            args: &["--model-calls", "0", "--session-id", "s-zero2"],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    let text = stdout_str(&out);
    assert!(text.contains("usage: model_calls=0"), "{text}");
    assert!(!text.contains("model-call:"), "{text}");
}

#[test]
fn exit_code_plain_failure() {
    let state = TempState::new("exitplain");
    let out = run(
        &state,
        RunCfg {
            args: &[
                "--model-calls",
                "1",
                "--exit-code",
                "7",
                "--session-id",
                "s-fail",
            ],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out), 7);
    let text = stdout_str(&out);
    assert!(text.contains("turn: failed"), "{text}");
    assert!(text.contains("exit_code=7"), "{text}");
    assert!(!text.contains("turn: completed"), "{text}");
}

#[test]
fn codex_turn_failed_on_exit_code() {
    let state = TempState::new("codexfail");
    let out = run(
        &state,
        RunCfg {
            args: &[
                "--protocol",
                "codex-jsonl",
                "--model-calls",
                "1",
                "--exit-code",
                "3",
                "--session-id",
                "s-cf",
            ],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out), 3);
    let events = json_lines(&stdout_str(&out));
    assert_eq!(events.last().unwrap()["type"], "turn.failed");
    assert!(events.iter().all(|e| e["type"] != "turn.completed"));
}

#[test]
fn opencode_error_event_verified_shape() {
    let state = TempState::new("ocfail");
    let out = run(
        &state,
        RunCfg {
            args: &[
                "--protocol",
                "opencode-json",
                "--model-calls",
                "1",
                "--exit-code",
                "1",
                "--session-id",
                "s-of",
            ],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out), 1);
    let events = json_lines(&stdout_str(&out));
    let last = events.last().unwrap();
    // Shape verified in SOURCE per providers-a §4.5 (run.ts reportRunError).
    assert_eq!(last["type"], "error");
    assert_eq!(last["sessionID"], "s-of");
    assert!(last["timestamp"].is_number());
    assert!(last["error"]["type"].is_string());
    assert!(last["error"]["message"].is_string());
}

#[test]
fn claude_error_result_on_exit_code() {
    let state = TempState::new("claudefail");
    let out = run(
        &state,
        RunCfg {
            args: &[
                "--protocol",
                "claude-stream-json",
                "--model-calls",
                "1",
                "--exit-code",
                "2",
                "--session-id",
                "s-clf",
            ],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out), 2);
    let events = json_lines(&stdout_str(&out));
    let last = events.last().unwrap();
    assert_eq!(last["type"], "result");
    assert_eq!(last["subtype"], "error");
    assert_eq!(last["is_error"], true);
}

#[test]
fn self_signal_term_and_usr1() {
    let state = TempState::new("selfsig");
    for (spec, want) in [("SIGTERM", libc::SIGTERM), ("USR1", libc::SIGUSR1)] {
        let out = run(
            &state,
            RunCfg {
                args: &[
                    "--model-calls",
                    "1",
                    "--signal",
                    spec,
                    "--session-id",
                    "s-sig",
                ],
                stdin: None,
                envs: &[],
                state_dir: true,
            },
        );
        assert_eq!(
            out.status.signal(),
            Some(want),
            "--signal {spec}: events must be emitted, then death by signal; stdout={} stderr={}",
            stdout_str(&out),
            stderr_str(&out)
        );
        assert!(stdout_str(&out).contains("turn: completed"));
    }
}

#[test]
fn external_sigterm_kills_hanging() {
    let state = TempState::new("extterm");
    let mut child = spawn(
        &state,
        RunCfg {
            args: &["--hang", "--session-id", "s-hang"],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    std::thread::sleep(Duration::from_millis(250));
    assert!(child.try_wait().unwrap().is_none(), "must still be hanging");
    kill_pid(child.id(), libc::SIGTERM);
    let status = wait_timeout(&mut child, 3000).expect("SIGTERM must kill");
    assert_eq!(status.signal(), Some(libc::SIGTERM));
}

#[test]
fn ignore_sigterm_survives_then_sigkill() {
    let state = TempState::new("ignterm");
    let mut child = spawn(
        &state,
        RunCfg {
            args: &["--hang", "--ignore-sigterm", "--session-id", "s-ign"],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    std::thread::sleep(Duration::from_millis(250));
    kill_pid(child.id(), libc::SIGTERM);
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        child.try_wait().unwrap().is_none(),
        "--ignore-sigterm must survive SIGTERM"
    );
    kill_pid(child.id(), libc::SIGKILL);
    let status = wait_timeout(&mut child, 3000).expect("SIGKILL must kill");
    assert_eq!(status.signal(), Some(libc::SIGKILL));
}

#[test]
fn crash_after_ms_segv() {
    let state = TempState::new("crash");
    let mut child = spawn(
        &state,
        RunCfg {
            args: &[
                "--hang",
                "--crash-after-ms",
                "200",
                "--session-id",
                "s-crash",
            ],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    let status = wait_timeout(&mut child, 5000).expect("crash thread must fire");
    assert_eq!(status.signal(), Some(libc::SIGSEGV));
}

#[test]
fn stdout_bytes_checksum_and_binary() {
    let state = TempState::new("bytes");
    const N: usize = 50_000;
    let out = run(
        &state,
        RunCfg {
            args: &[
                "--stdout-bytes",
                "50000",
                "--protocol",
                "codex-jsonl",
                "--session-id",
                "s-bytes",
            ],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out), 0, "{}", stderr_str(&out));
    assert_eq!(out.stdout.len(), N);
    let expected = expected_pattern(N);
    assert_eq!(
        out.stdout, expected,
        "stdout must be exactly the documented pattern"
    );
    assert!(
        expected.contains(&0),
        "pattern must contain NUL bytes (binary-safe)"
    );
    let want = format!("fnv1a64={:016x}", fnv1a64(&expected));
    assert!(
        stderr_str(&out).contains(&want),
        "stderr missing {want}: {}",
        stderr_str(&out)
    );
    assert!(stderr_str(&out).contains("stdout_bytes=50000"));
}

#[test]
fn stdout_bytes_with_exit_code() {
    let state = TempState::new("bytesexit");
    let out = run(
        &state,
        RunCfg {
            args: &[
                "--stdout-bytes",
                "1234",
                "--exit-code",
                "5",
                "--session-id",
                "s-bx",
            ],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out), 5);
    assert_eq!(out.stdout.len(), 1234);
    assert!(stderr_str(&out).contains("stdout_bytes=1234"));
}

#[test]
fn stdin_prompt_text() {
    let state = TempState::new("stdinprompt");
    let out = run(
        &state,
        RunCfg {
            args: &[
                "--protocol",
                "codex-jsonl",
                "--stdin-prompt",
                "--session-id",
                "s-stdin",
            ],
            stdin: Some(b"hello mock\n"),
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out), 0, "{}", stderr_str(&out));
    let events = json_lines(&stdout_str(&out));
    // Preview sanitises control chars (incl. the trailing newline) to '?'.
    assert_eq!(events[0]["mock_prompt_preview"], "hello mock?");
    assert_eq!(events[0]["mock_prompt_len"], 11);
}

#[test]
fn piped_stdin_auto_read() {
    let state = TempState::new("autostdin");
    let out = run(
        &state,
        RunCfg {
            args: &["--session-id", "s-auto"],
            stdin: Some(b"auto prompt text"),
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out), 0);
    assert!(
        stdout_str(&out).contains("prompt: auto prompt text"),
        "{}",
        stdout_str(&out)
    );
}

#[test]
fn no_stdin_skips_piped_input() {
    let state = TempState::new("nostdin");
    let out = run(
        &state,
        RunCfg {
            args: &["--no-stdin", "--session-id", "s-nostdin"],
            stdin: Some(b"ignored text"),
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out), 0);
    let text = stdout_str(&out);
    assert!(text.contains("prompt: \n"), "{text}");
    assert!(!text.contains("ignored text"), "{text}");
}

#[test]
fn stream_json_stdin_extraction() {
    let state = TempState::new("streamin");
    let input = "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"hello stream\"}]}}\n\
                 {\"type\":\"system\",\"subtype\":\"init\"}\n";
    let out = run(
        &state,
        RunCfg {
            args: &[
                "--protocol",
                "codex-jsonl",
                "--stdin-prompt",
                "--input-format",
                "stream-json",
                "--session-id",
                "s-sj",
            ],
            stdin: Some(input.as_bytes()),
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out), 0, "{}", stderr_str(&out));
    let events = json_lines(&stdout_str(&out));
    assert_eq!(events[0]["mock_prompt_preview"], "hello stream");
}

#[test]
fn stream_json_stdin_bad_line_exit2() {
    let state = TempState::new("streaminbad");
    let out = run(
        &state,
        RunCfg {
            args: &[
                "--stdin-prompt",
                "--input-format",
                "stream-json",
                "--session-id",
                "s-sjbad",
            ],
            stdin: Some(b"this is not json\n"),
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out), 2);
    assert!(
        stderr_str(&out).contains("stream-json"),
        "{}",
        stderr_str(&out)
    );
}

#[test]
fn session_create_and_resume_counts() {
    let state = TempState::new("resume");
    let out1 = run(
        &state,
        RunCfg {
            args: &[
                "--protocol",
                "codex-jsonl",
                "--model-calls",
                "2",
                "--session-id",
                "s-resume",
            ],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out1), 0);
    let ev1 = json_lines(&stdout_str(&out1));
    assert_eq!(ev1[0]["mock_resumed"], false);
    assert_eq!(ev1[0]["mock_prior_turns"], 0);

    let out2 = run(
        &state,
        RunCfg {
            args: &[
                "--protocol",
                "codex-jsonl",
                "--model-calls",
                "1",
                "--resume=s-resume",
            ],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out2), 0, "{}", stderr_str(&out2));
    let ev2 = json_lines(&stdout_str(&out2));
    assert_eq!(ev2[0]["thread_id"], "s-resume");
    assert_eq!(ev2[0]["mock_resumed"], true);
    assert_eq!(ev2[0]["mock_prior_turns"], 1);

    // --session-id on an existing id also continues it.
    let out3 = run(
        &state,
        RunCfg {
            args: &["--model-calls", "1", "--session-id", "s-resume"],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out3), 0);
    assert!(
        stdout_str(&out3).contains("resumed=true prior_turns=2"),
        "{}",
        stdout_str(&out3)
    );

    let rec: Value =
        serde_json::from_str(&fs::read_to_string(state.session_file("s-resume")).unwrap()).unwrap();
    assert_eq!(rec["turn_count"], 3);
    assert_eq!(rec["total_model_calls"], 4);
    assert_eq!(rec["total_input_tokens"], 400);
}

#[test]
fn continue_resumes_last() {
    let state = TempState::new("cont");
    let out = run(
        &state,
        RunCfg {
            args: &["--session-id", "older"],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out), 0);
    std::thread::sleep(Duration::from_millis(20));
    let out = run(
        &state,
        RunCfg {
            args: &["--session-id", "newer"],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out), 0);
    std::thread::sleep(Duration::from_millis(20));
    let out = run(
        &state,
        RunCfg {
            args: &["--continue"],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out), 0, "{}", stderr_str(&out));
    assert!(
        stdout_str(&out).contains("session: newer resumed=true prior_turns=1"),
        "{}",
        stdout_str(&out)
    );
}

#[test]
fn resume_unknown_exit2() {
    let state = TempState::new("resumeunk");
    let out = run(
        &state,
        RunCfg {
            args: &["--resume=nope"],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out), 2);
    assert!(
        stderr_str(&out).contains("unknown session"),
        "{}",
        stderr_str(&out)
    );
    // --continue with no sessions at all is also exit 2.
    let out = run(
        &state,
        RunCfg {
            args: &["--continue"],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out), 2);
}

#[test]
fn session_flags_conflict_exit2() {
    let state = TempState::new("conflict");
    let out = run(
        &state,
        RunCfg {
            args: &["--session-id", "abc", "--resume=xyz"],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out), 2);
    assert!(
        stderr_str(&out).contains("--session-id"),
        "{}",
        stderr_str(&out)
    );
}

#[test]
fn invalid_session_id_exit2() {
    let state = TempState::new("badid");
    // Rule set is vivarium-providers::validate_session_id's (F-13):
    // a leading dot is fine, a leading '-' or '/' or space is not.
    for bad in ["../evil", "-flag", "a/b", "with space"] {
        let out = run(
            &state,
            RunCfg {
                args: &["--session-id", bad],
                stdin: None,
                envs: &[],
                state_dir: true,
            },
        );
        assert_eq!(exit_code(&out), 2, "session id {bad:?} must be rejected");
    }
    // Nothing must have escaped the state dir.
    assert!(!state.path().parent().unwrap().join("evil.json").exists());
}

#[test]
fn generated_session_id_uuid_shape() {
    let state = TempState::new("genid");
    let out = run(
        &state,
        RunCfg {
            args: &[],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out), 0);
    let text = stdout_str(&out);
    let first = text.lines().next().unwrap();
    let id = first
        .strip_prefix("session: ")
        .and_then(|rest| rest.split_whitespace().next())
        .expect("session id token");
    assert_eq!(id.len(), 36, "uuid shape: {id}");
    assert_eq!(id.matches('-').count(), 4);
    assert_eq!(&id[14..15], "4", "uuid version nibble: {id}");
    assert!(state.session_file(id).exists());
}

#[test]
fn session_file_permissions() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let state = TempState::new("perms");
        let out = run(
            &state,
            RunCfg {
                args: &["--session-id", "s-perm"],
                stdin: None,
                envs: &[],
                state_dir: true,
            },
        );
        assert_eq!(exit_code(&out), 0);
        let dir_mode = fs::metadata(state.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "state dir must be private");
        let file_mode = fs::metadata(state.session_file("s-perm"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600, "session file must be private");
    }
}

#[test]
fn validation_exit2() {
    let state = TempState::new("validate");
    for args in [
        vec!["--exit-code", "300"],
        vec!["--signal", "NOPE"],
        vec!["--model-calls", "100001"],
        vec!["--alloc-step-mb", "2"],
        vec!["--step-ms", "50"],
        vec!["--alloc-mb", "6", "--alloc-step-mb", "2"],
    ] {
        let out = run(
            &state,
            RunCfg {
                args: &args,
                stdin: None,
                envs: &[],
                state_dir: true,
            },
        );
        assert_eq!(
            exit_code(&out),
            2,
            "args {args:?} must exit 2, stderr={}",
            stderr_str(&out)
        );
    }
}

#[test]
fn alloc_oneshot_hold_timing() {
    let state = TempState::new("alloc");
    let start = Instant::now();
    let out = run(
        &state,
        RunCfg {
            args: &[
                "--alloc-mb",
                "8",
                "--hold-ms",
                "300",
                "--session-id",
                "s-alloc",
            ],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    let elapsed = start.elapsed();
    assert_eq!(exit_code(&out), 0, "{}", stderr_str(&out));
    assert!(
        stderr_str(&out).contains("allocated_mb=8 touched_bytes=8388608"),
        "{}",
        stderr_str(&out)
    );
    assert!(
        elapsed >= Duration::from_millis(250),
        "hold-ms not honoured: {elapsed:?}"
    );
}

#[test]
fn alloc_gradual_steps() {
    let state = TempState::new("allocgrad");
    let start = Instant::now();
    let out = run(
        &state,
        RunCfg {
            args: &[
                "--alloc-mb",
                "6",
                "--alloc-step-mb",
                "2",
                "--step-ms",
                "80",
                "--hold-ms",
                "400",
                "--session-id",
                "s-grad",
            ],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    let elapsed = start.elapsed();
    assert_eq!(exit_code(&out), 0, "{}", stderr_str(&out));
    let err = stderr_str(&out);
    for now in [
        "allocated_mb_now=2",
        "allocated_mb_now=4",
        "allocated_mb_now=6",
    ] {
        assert!(err.contains(now), "missing step {now}:\n{err}");
    }
    assert!(
        err.contains("allocated_mb=6 touched_bytes=6291456"),
        "{err}"
    );
    assert!(
        elapsed >= Duration::from_millis(300),
        "gradual+hold timing: {elapsed:?}"
    );
}

#[test]
fn reclaimable_lifecycle_and_sweep() {
    let state = TempState::new("reclaim");
    // Graceful run: file removed on exit.
    let out = run(
        &state,
        RunCfg {
            args: &["--reclaimable-mb", "4", "--session-id", "s-rec"],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out), 0, "{}", stderr_str(&out));
    assert!(
        stderr_str(&out).contains("reclaimable_mb=4"),
        "{}",
        stderr_str(&out)
    );
    assert!(
        state.reclaimable_files().is_empty(),
        "graceful exit must remove the file"
    );

    // Hanging run: file exists at full size while held.
    let mut child = spawn(
        &state,
        RunCfg {
            args: &["--reclaimable-mb", "4", "--hang", "--session-id", "s-rec2"],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut found: Option<PathBuf> = None;
    while Instant::now() < deadline {
        if let Some(p) = state.reclaimable_files().into_iter().next() {
            found = Some(p);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let file = found.expect("reclaimable file must exist while hanging");
    assert_eq!(fs::metadata(&file).unwrap().len(), 4 * 1024 * 1024);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    // SIGKILL cannot run cleanup: the file is orphaned...
    kill_pid(child.id(), libc::SIGKILL);
    assert!(wait_timeout(&mut child, 3000).is_some());
    assert!(file.exists(), "SIGKILL leaves the file (documented)");
    // ...and the next run in the same state dir sweeps it.
    let out = run(
        &state,
        RunCfg {
            args: &["--session-id", "s-after"],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out), 0);
    assert!(
        state.reclaimable_files().is_empty(),
        "stale reclaimable file must be swept"
    );
}

#[test]
fn spawn_children_tree_and_cleanup_on_parent_kill() {
    let state = TempState::new("children");
    let mut child = spawn(
        &state,
        RunCfg {
            args: &["--spawn-children", "3", "--hang", "--session-id", "s-kids"],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    let parent = child.id();
    // Wait for the full child tree.
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut kids: Vec<u32> = Vec::new();
    while Instant::now() < deadline {
        kids = children_of(parent);
        if kids.len() == 3 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        kids.len(),
        3,
        "expected 3 children of {parent}, got {kids:?}"
    );
    assert!(kids.iter().all(|k| pid_alive(*k)));

    // Kill only the parent: children must not survive it (PDEATHSIG).
    kill_pid(parent, libc::SIGKILL);
    assert!(wait_timeout(&mut child, 3000).is_some());
    for kid in &kids {
        assert!(
            wait_pid_gone(*kid, 3000),
            "child {kid} survived parent SIGKILL"
        );
    }
}

#[test]
fn spawn_children_graceful_exit_cleans_up() {
    let state = TempState::new("children2");
    let out = run(
        &state,
        RunCfg {
            args: &["--spawn-children", "2", "--session-id", "s-kids2"],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out), 0, "{}", stderr_str(&out));
    let err = stderr_str(&out);
    let mut pids: Vec<u32> = Vec::new();
    for line in err.lines() {
        if let Some(rest) = line.split("child pid=").nth(1) {
            if let Ok(pid) = rest.trim().parse::<u32>() {
                pids.push(pid);
            }
        }
    }
    assert_eq!(pids.len(), 2, "stderr must report both children:\n{err}");
    for pid in &pids {
        assert!(
            wait_pid_gone(*pid, 3000),
            "child {pid} survived graceful parent exit"
        );
    }
}

#[test]
fn slow_output_timing() {
    let state = TempState::new("slow");
    let start = Instant::now();
    let out = run(
        &state,
        RunCfg {
            args: &[
                "--model-calls",
                "3",
                "--slow-output-ms",
                "50",
                "--session-id",
                "s-slow",
            ],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    let elapsed = start.elapsed();
    assert_eq!(exit_code(&out), 0);
    // 11 plain lines -> 10 delays of 50 ms = 500 ms nominal.
    assert!(
        elapsed >= Duration::from_millis(400),
        "slow-output too fast: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "slow-output too slow: {elapsed:?}"
    );
}

#[test]
fn env_selects_protocol_and_state_dir() {
    let state = TempState::new("envsel");
    let dir = state.path().to_str().unwrap().to_string();
    let out = run(
        &state,
        RunCfg {
            args: &[],
            stdin: None,
            envs: &[
                ("VIVARIUM_MOCK_PROTOCOL", "codex-jsonl"),
                ("VIVARIUM_MOCK_MODEL_CALLS", "1"),
                ("VIVARIUM_MOCK_STATE_DIR", &dir),
            ],
            state_dir: false,
        },
    );
    assert_eq!(exit_code(&out), 0, "{}", stderr_str(&out));
    let events = json_lines(&stdout_str(&out));
    assert_eq!(events[0]["type"], "thread.started");
    assert_eq!(events.last().unwrap()["usage"]["model_calls"], 1);
    assert!(!known_ids(&state).is_empty());
}

fn known_ids(state: &TempState) -> Vec<String> {
    let mut ids = Vec::new();
    if let Ok(entries) = fs::read_dir(state.path().join("sessions")) {
        for e in entries.flatten() {
            if let Some(stem) = e.path().file_stem().and_then(|s| s.to_str()) {
                ids.push(stem.to_string());
            }
        }
    }
    ids
}

#[test]
fn env_hang_bool() {
    let state = TempState::new("envhang");
    let mut child = spawn(
        &state,
        RunCfg {
            args: &["--session-id", "s-envhang"],
            stdin: None,
            envs: &[("VIVARIUM_MOCK_HANG", "true")],
            state_dir: true,
        },
    );
    std::thread::sleep(Duration::from_millis(250));
    assert!(
        child.try_wait().unwrap().is_none(),
        "bool env VIVARIUM_MOCK_HANG=true must hang"
    );
    kill_pid(child.id(), libc::SIGKILL);
    assert!(wait_timeout(&mut child, 3000).is_some());
}

#[test]
fn prompt_positional_and_flag_combined() {
    let state = TempState::new("promptcombo");
    let out = run(
        &state,
        RunCfg {
            args: &[
                "--protocol",
                "codex-jsonl",
                "--session-id",
                "s-pc",
                "-p",
                "flagpart",
                "pospart",
            ],
            stdin: None,
            envs: &[],
            state_dir: true,
        },
    );
    assert_eq!(exit_code(&out), 0, "{}", stderr_str(&out));
    let events = json_lines(&stdout_str(&out));
    // Documented order: stdin, positional, then --prompt. The joining
    // newline is sanitised to '?' in the preview.
    assert_eq!(events[0]["mock_prompt_preview"], "pospart?flagpart");
}

// ---- TTY tests ----------------------------------------------------------

fn set_winsize(fd: i32, cols: u16, rows: u16) {
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let rc = unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &ws) };
    assert_eq!(
        rc,
        0,
        "TIOCSWINSZ failed: {}",
        std::io::Error::last_os_error()
    );
}

/// Read from a pty master until `needle` appears or the deadline passes.
/// Returns everything read (lossy).
fn pty_read_until(master: i32, needle: &str, timeout_ms: u64) -> String {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut acc = String::new();
    let mut buf = [0u8; 4096];
    while Instant::now() < deadline {
        if acc.contains(needle) {
            break;
        }
        let mut pfd = libc::pollfd {
            fd: master,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, 100) };
        if rc > 0 && (pfd.revents & libc::POLLIN) != 0 {
            let n = unsafe { libc::read(master, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n > 0 {
                acc.push_str(&String::from_utf8_lossy(&buf[..n as usize]));
            }
        }
    }
    acc
}

struct PtyChild {
    child: Child,
    master: std::fs::File,
}

impl PtyChild {
    fn spawn_tty(state: &TempState, extra: &[&str]) -> PtyChild {
        let mut master_fd: libc::c_int = -1;
        let mut slave_fd: libc::c_int = -1;
        let rc = unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(rc, 0, "openpty failed: {}", std::io::Error::last_os_error());
        set_winsize(master_fd, 80, 24);
        let slave = unsafe { std::fs::File::from_raw_fd(slave_fd) };
        let mut cmd = Command::new(bin());
        for key in MOCK_ENVS {
            cmd.env_remove(key);
        }
        cmd.arg("--state-dir").arg(state.path()).arg("--tty");
        cmd.args(extra);
        cmd.stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave.try_clone().unwrap()));
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::ioctl(0, libc::TIOCSCTTY, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                let pg = libc::tcgetpgrp(0);
                if pg >= 0 {
                    libc::tcsetpgrp(0, pg);
                }
                Ok(())
            });
        }
        let child = cmd.spawn().expect("spawn tty mock");
        drop(slave);
        let master = unsafe { std::fs::File::from_raw_fd(master_fd) };
        PtyChild { child, master }
    }

    fn master_fd(&self) -> i32 {
        use std::os::unix::io::AsRawFd;
        self.master.as_raw_fd()
    }

    fn write_byte(&self, byte: u8) {
        let rc =
            unsafe { libc::write(self.master_fd(), [byte].as_ptr() as *const libc::c_void, 1) };
        assert_eq!(rc, 1, "pty write failed");
    }
}

impl Drop for PtyChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn tty_banner_winch_and_ctrl_c() {
    let state = TempState::new("tty");
    let mut pty = PtyChild::spawn_tty(
        &state,
        &[
            "--protocol",
            "plain",
            "--model-calls",
            "1",
            "--session-id",
            "s-tty",
        ],
    );
    let seen = pty_read_until(pty.master_fd(), "turn: completed", 5000);
    assert!(
        seen.contains("cols=80 rows=24"),
        "banner must report initial size:\n{seen}"
    );
    assert!(
        seen.contains("session: s-tty"),
        "protocol events must go to /dev/tty:\n{seen}"
    );

    // Resize the pty: the mock must observe SIGWINCH and report the new size.
    set_winsize(pty.master_fd(), 100, 30);
    let seen2 = pty_read_until(pty.master_fd(), "winch: cols=100 rows=30", 5000);
    assert!(
        seen2.contains("winch: cols=100 rows=30"),
        "SIGWINCH not reported:\n{seen2}"
    );

    // ^C (raw-mode byte 0x03) -> "interrupt" and exit 130.
    pty.write_byte(0x03);
    let status = wait_timeout(&mut pty.child, 5000).expect("mock must exit after ^C");
    assert_eq!(status.code(), Some(130), "^C must exit 130, got {status:?}");
}

#[test]
fn tty_quit_with_q() {
    let state = TempState::new("ttyq");
    let mut pty = PtyChild::spawn_tty(
        &state,
        &[
            "--protocol",
            "plain",
            "--model-calls",
            "1",
            "--session-id",
            "s-ttyq",
        ],
    );
    let seen = pty_read_until(pty.master_fd(), "turn: completed", 5000);
    assert!(seen.contains("session: s-ttyq"), "{seen}");
    pty.write_byte(b'q');
    let status = wait_timeout(&mut pty.child, 5000).expect("mock must exit after q");
    assert_eq!(status.code(), Some(0), "q must exit 0, got {status:?}");
}

#[test]
fn tty_requires_controlling_terminal() {
    let state = TempState::new("ttynoctty");
    let mut cmd = Command::new(bin());
    for key in MOCK_ENVS {
        cmd.env_remove(key);
    }
    cmd.arg("--state-dir")
        .arg(state.path())
        .arg("--tty")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let out = cmd.output().expect("run without ctty");
    assert_eq!(
        exit_code(&out),
        2,
        "--tty without a controlling terminal must exit 2"
    );
    assert!(
        stderr_str(&out).contains("/dev/tty"),
        "{}",
        stderr_str(&out)
    );
}
