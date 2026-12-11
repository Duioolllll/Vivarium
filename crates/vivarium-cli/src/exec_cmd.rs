//! `vivarium exec`: admission + reservation claim in the daemon, then
//! `systemd-run --user --scope` and the workload exec in place (same
//! PID, caller's stdio/terminal/signals/exit status). Probe argv
//! (version/help) execs directly without admission (ARCH §2.4).
//! Daemon absent exits 75; placement/capacity refusals exit 78 with
//! the frozen diagnostic code on one stderr line (D55). The wrapper
//! never writes to stdout.

use std::ffi::OsString;
use std::io::IsTerminal;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{bail, Result};
use serde_json::{json, Value};
use vivarium_core::runtime_model::{CLI_DAEMON_UNAVAILABLE_EXIT_CODE, CLI_REFUSAL_EXIT_CODE};
use vivarium_daemon::{Client, Paths, RpcError, CONNECTION_CAPACITY_MESSAGE};

/// Single-argument probe argv that bypasses admission: version and
/// help queries must not reserve memory (ARCH §2.4, Tier A wrappers).
const PROBE_ARGS: &[&[u8]] = &[b"--version", b"-V", b"--help", b"-h", b"version", b"help"];

fn is_probe(command: &[OsString]) -> bool {
    command.len() == 2
        && PROBE_ARGS
            .iter()
            .any(|probe| command[1].as_bytes() == *probe)
}

/// Hard limits requested by the daemon reply (D3), additive fields:
/// absent in old daemon replies, which parse as no limits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ScopeLimits {
    memory_max_bytes: Option<u64>,
    memory_swap_max_bytes: Option<u64>,
    cpu_max: Option<(u64, u64)>,
    cpu_weight: Option<u32>,
}

impl ScopeLimits {
    fn any(&self) -> bool {
        self.memory_max_bytes.is_some()
            || self.memory_swap_max_bytes.is_some()
            || self.cpu_max.is_some()
            || self.cpu_weight.is_some()
    }
    fn from_reply(prepared: &Value) -> Self {
        Self {
            memory_max_bytes: prepared["memory_max_bytes"].as_u64(),
            memory_swap_max_bytes: prepared["memory_swap_max_bytes"].as_u64(),
            cpu_max: prepared["cpu_max"]
                .as_array()
                .and_then(|pair| Some((pair.first()?.as_u64()?, pair.get(1)?.as_u64()?))),
            cpu_weight: prepared["cpu_weight"]
                .as_u64()
                .and_then(|w| u32::try_from(w).ok()),
        }
    }
    fn from_env() -> Self {
        let parse = |name: &str| std::env::var(name).ok().and_then(|v| v.parse().ok());
        Self {
            memory_max_bytes: parse("VIVARIUM_LIMIT_MEMORY_MAX"),
            memory_swap_max_bytes: parse("VIVARIUM_LIMIT_MEMORY_SWAP_MAX"),
            cpu_max: match (
                parse("VIVARIUM_LIMIT_CPU_QUOTA"),
                parse("VIVARIUM_LIMIT_CPU_PERIOD"),
            ) {
                (Some(q), Some(p)) => Some((q, p)),
                _ => None,
            },
            cpu_weight: parse("VIVARIUM_LIMIT_CPU_WEIGHT").and_then(|v: u64| u32::try_from(v).ok()),
        }
    }
    fn clear_env() {
        for name in [
            "VIVARIUM_LIMIT_MEMORY_MAX",
            "VIVARIUM_LIMIT_MEMORY_SWAP_MAX",
            "VIVARIUM_LIMIT_CPU_QUOTA",
            "VIVARIUM_LIMIT_CPU_PERIOD",
            "VIVARIUM_LIMIT_CPU_WEIGHT",
        ] {
            std::env::remove_var(name);
        }
    }
}

/// Build the `systemd-run --user --scope` argv (without the program).
/// `--collect` removes the scope when the workload exits. When hard
/// limits were requested, the payload runs through this binary's
/// `--vivarium-scope-check` step inside the new scope (same PID):
/// it reads the kernel limits back from its own cgroup and refuses
/// before the final execve on any mismatch (D3).
#[allow(clippy::too_many_arguments)]
fn scope_argv(
    unit: &str,
    slice: &str,
    owner_nonce: &str,
    agent_id: &str,
    command: &[OsString],
    no_expand: bool,
    wrapper: Option<&OsString>,
    limits: &ScopeLimits,
) -> Vec<OsString> {
    let mut argv: Vec<OsString> = vec![
        "--user".into(),
        "--scope".into(),
        "--collect".into(),
        format!("--slice={slice}").into(),
        "--unit".into(),
        unit.into(),
        format!("--setenv=VIVARIUM_OWNER_NONCE={owner_nonce}").into(),
        format!("--setenv=VIVARIUM_AGENT_ID={agent_id}").into(),
    ];
    if let Some(max) = limits.memory_max_bytes {
        argv.push(format!("--property=MemoryMax={max}").into());
        argv.push(format!("--setenv=VIVARIUM_LIMIT_MEMORY_MAX={max}").into());
    }
    if let Some(swap) = limits.memory_swap_max_bytes {
        argv.push(format!("--property=MemorySwapMax={swap}").into());
        argv.push(format!("--setenv=VIVARIUM_LIMIT_MEMORY_SWAP_MAX={swap}").into());
    }
    if let Some((quota, period)) = limits.cpu_max {
        argv.push(
            format!(
                "--property=CPUQuota={}",
                vivarium_sys::cgroup::cpu_quota_percent(quota, period)
            )
            .into(),
        );
        argv.push(format!("--property=CPUQuotaPeriodSec={period}us").into());
        argv.push(format!("--setenv=VIVARIUM_LIMIT_CPU_QUOTA={quota}").into());
        argv.push(format!("--setenv=VIVARIUM_LIMIT_CPU_PERIOD={period}").into());
    }
    if let Some(weight) = limits.cpu_weight {
        argv.push(format!("--property=CPUWeight={weight}").into());
        argv.push(format!("--setenv=VIVARIUM_LIMIT_CPU_WEIGHT={weight}").into());
    }
    if no_expand {
        argv.push("--expand-environment=no".into());
    }
    argv.push("--".into());
    let payload: Vec<OsString> = match wrapper {
        Some(exe) if limits.any() => {
            let mut wrapped: Vec<OsString> =
                vec![exe.clone(), "--vivarium-scope-check".into(), "--".into()];
            wrapped.extend(command.iter().cloned());
            wrapped
        }
        _ => command.to_vec(),
    };
    argv.extend(
        payload
            .iter()
            .map(|arg| vivarium_sys::systemd_run_escape_arg(arg, no_expand)),
    );
    argv
}

/// Hidden in-scope step (D3): runs as the scope's main process before
/// the payload execve. Reads the kernel limits back from its own
/// cgroup (`/proc/self/cgroup`) and refuses (exit 78, payload never
/// runs) on any mismatch with the requested limits in the
/// `VIVARIUM_LIMIT_*` environment. Intercepted in `main` before clap.
pub(crate) fn scope_check_entrypoint() -> Option<Result<i32>> {
    let mut args = std::env::args_os();
    let _program = args.next()?;
    if args.next()? != OsString::from("--vivarium-scope-check") {
        return None;
    }
    let rest: Vec<OsString> = args.collect();
    let payload: Vec<OsString> = match rest.first() {
        Some(sep) if sep == "--" => rest[1..].to_vec(),
        _ => rest,
    };
    if payload.is_empty() {
        return Some(Err(anyhow::anyhow!("scope-check payload missing")));
    }
    Some(scope_check(&payload))
}

fn scope_check(payload: &[OsString]) -> Result<i32> {
    let limits = ScopeLimits::from_env();
    let cgroup_file = std::fs::read_to_string("/proc/self/cgroup")
        .map_err(|error| anyhow::anyhow!("cannot read /proc/self/cgroup: {error}"))?;
    let group = cgroup_file
        .lines()
        .find(|line| line.starts_with("0::"))
        .map(|line| line[3..].trim_start_matches('/').to_owned())
        .ok_or_else(|| anyhow::anyhow!("no unified cgroup for scope-check"))?;
    let dir = std::path::Path::new(vivarium_sys::cgroup::MOUNT).join(group);
    if let Err(error) = vivarium_sys::cgroup::limits_match(
        &dir,
        limits.memory_max_bytes,
        None,
        limits.memory_swap_max_bytes,
        limits.cpu_max,
        limits.cpu_weight,
    ) {
        eprintln!("vivarium: refused: limit_mismatch: {error}");
        return Ok(CLI_REFUSAL_EXIT_CODE);
    }
    ScopeLimits::clear_env();
    direct_exec(payload)
}

fn direct_exec(command: &[OsString]) -> Result<i32> {
    // Inherit nothing ignored: SIGPIPE & co. return to default before
    // the workload image replaces us (ARCH §2.4, SP-1).
    vivarium_sys::tmux::reset_ignored_signals()?;
    let mut cmd = Command::new(&command[0]);
    cmd.args(&command[1..]);
    Err(cmd.exec().into())
}

/// Structured refusal mapping (D96): prefer `error.data.code` when
/// present, fall back to the message text (v0.1-compatible output).
/// Transient daemon RPC errors that callers may retry/reconnect
/// on: BUSY (-32001, also sent at accept time), response timeout
/// (-32002), and the connection-capacity overload (-32000 domain
/// error distinguishable only by its message). Shared by the
/// exec.prepare loop (R-D8) and run_cmd status polling (R-D9b) so
/// a moment of daemon pressure cannot kill a waiting/running
/// workload on either path.
pub(crate) fn is_transient_rpc(rpc: &RpcError) -> bool {
    rpc.is_busy() || rpc.is_timeout() || rpc.message == CONNECTION_CAPACITY_MESSAGE
}

fn refusal_exit(error: &anyhow::Error) -> Option<i32> {
    let rpc = error.downcast_ref::<RpcError>()?;
    use vivarium_core::runtime_model::RpcErrorCode;
    if !matches!(
        rpc.code,
        code if code == RpcErrorCode::Capacity.code()
            || code == RpcErrorCode::PlacementRefused.code()
            || code == RpcErrorCode::AccountingOverlap.code()
    ) {
        return None;
    }
    match rpc.data.as_ref().and_then(|data| data["code"].as_str()) {
        Some(code) => {
            let detail = rpc
                .message
                .strip_prefix(&format!("{code}: "))
                .unwrap_or(&rpc.message);
            eprintln!("vivarium: refused: {code}: {detail}");
        }
        None => eprintln!("vivarium: refused: {}", rpc.message),
    }
    Some(CLI_REFUSAL_EXIT_CODE)
}

pub fn run(agent: String, worktree: PathBuf, command: Vec<OsString>) -> Result<i32> {
    if is_probe(&command) {
        // No admission, no daemon contact (works while the daemon is down).
        return direct_exec(&command);
    }
    let paths = Paths::from_env()?;
    let mut client = match Client::connect(&paths.socket) {
        Ok(client) => client,
        Err(_) => {
            eprintln!("vivarium: daemon unavailable");
            return Ok(CLI_DAEMON_UNAVAILABLE_EXIT_CODE);
        }
    };
    let io_mode = if std::io::stdin().is_terminal() || std::io::stdout().is_terminal() {
        "tty"
    } else {
        "stdio"
    };
    // Admission queue (F3): re-send exec.prepare with the SAME
    // idempotency key (and the lease token once issued) until the
    // reservation is claimed or refused; the daemon promotes on
    // replay through the same decide path as `run`.
    let idempotency_key = vivarium_sys::random_hex_bytes(16)
        .map_err(|_| anyhow::anyhow!("cannot generate random bytes"))?;
    let mut lease_token: Option<String> = None;
    let mut ever_ok = false;
    let prepared: Value = loop {
        let mut params = json!({
            "agent": agent,
            "worktree": worktree,
            "pid": std::process::id(),
            "program": command[0].to_string_lossy(),
            "io_mode": io_mode,
            "idempotency_key": idempotency_key,
        });
        if let Some(token) = &lease_token {
            params["lease_token"] = json!(token);
        }
        match client.call::<Value>("exec.prepare", params) {
            Ok(value) => {
                ever_ok = true;
                if let Some(token) = value["lease_token"].as_str() {
                    lease_token = Some(token.to_owned());
                }
                if value["state"].as_str() == Some("queued") {
                    std::thread::sleep(std::time::Duration::from_millis(250));
                    continue;
                }
                break value;
            }
            Err(error) => {
                if let Some(code) = refusal_exit(&error) {
                    return Ok(code);
                }
                let rpc = error.downcast_ref::<RpcError>();
                // Transient RPC errors are retryable with the same
                // idempotency key/lease: BUSY (-32001, also sent at
                // accept time), response timeout (-32002), and the
                // connection-capacity overload (a -32000 domain error
                // distinguishable only by this message, matched here
                // in one place).
                let transient = rpc.is_some_and(is_transient_rpc);
                if !transient && rpc.is_some() {
                    // The daemon answered with a terminal RPC error
                    // for this reservation (failed/released/expired,
                    // lease mismatch). Only transport errors
                    // (connect/IO/EOF) otherwise retry via reconnect;
                    // retrying a domain error loops forever.
                    return Err(error);
                }
                if !ever_ok && !transient {
                    return Err(error);
                }
                // Daemon restart mid-wait: reconnect and keep the
                // same idempotency key + lease token.
                std::thread::sleep(std::time::Duration::from_millis(250));
                if let Ok(reconnected) = Client::connect(&paths.socket) {
                    client = reconnected;
                }
            }
        }
    };
    let text = |field: &str| -> Result<String> {
        prepared[field]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| anyhow::anyhow!("daemon exec.prepare reply lacks {field}"))
    };
    let limits = ScopeLimits::from_reply(&prepared);
    let wrapper = if limits.any() {
        Some(
            std::env::current_exe()
                .map_err(|error| anyhow::anyhow!("cannot locate vivarium binary: {error}"))?
                .into_os_string(),
        )
    } else {
        None
    };
    let argv = scope_argv(
        &text("unit")?,
        &text("slice")?,
        &text("owner_nonce")?,
        &text("agent_id")?,
        &command,
        vivarium_sys::systemd_run_no_expand_supported(),
        wrapper.as_ref(),
        &limits,
    );
    vivarium_sys::tmux::reset_ignored_signals()?;
    let mut cmd = Command::new("systemd-run");
    cmd.args(&argv).current_dir(&worktree);
    let error = cmd.exec();
    bail!("cannot exec through systemd-run: {error}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;

    #[test]
    fn scope_argv_no_expand_keeps_bytes_and_adds_flag() {
        let command: Vec<OsString> = vec![
            OsString::from("/bin/echo"),
            OsString::from("$HOME"),
            OsString::from("a$$b"),
            OsString::from_vec(vec![0xff, b'$', 0xfe]),
        ];
        let argv = scope_argv(
            "agent-a1.scope",
            "vivarium.slice",
            "noncehex",
            "a1",
            &command,
            true,
            None,
            &ScopeLimits::default(),
        );
        assert!(argv.iter().any(|a| a == "--expand-environment=no"));
        let tail: Vec<&[u8]> = argv[10..].iter().map(|a| a.as_bytes()).collect();
        assert_eq!(
            tail,
            [
                b"/bin/echo".as_slice(),
                b"$HOME".as_slice(),
                b"a$$b".as_slice(),
                &[0xff, b'$', 0xfe][..],
            ]
        );
    }

    #[test]
    fn probe_argv_table() {
        for arg in ["--version", "-V", "--help", "-h", "version", "help"] {
            assert!(is_probe(&[OsString::from("claude"), arg.into()]), "{arg}");
        }
        for args in [
            vec!["claude"],
            vec!["claude", "--version", "extra"],
            vec!["claude", "-p", "hi"],
            vec!["claude", "--resume", "x"],
            vec!["claude", ""],
        ] {
            let command: Vec<OsString> = args.into_iter().map(OsString::from).collect();
            assert!(!is_probe(&command), "{command:?}");
        }
    }

    #[test]
    fn scope_argv_escapes_dollars_and_keeps_bytes() {
        let command: Vec<OsString> = vec![
            OsString::from("/bin/echo"),
            OsString::from("$HOME"),
            OsString::from("a$$b"),
            OsString::from("plain"),
            OsString::from_vec(vec![0xff, b'$', 0xfe]),
            OsString::from(""),
        ];
        let argv = scope_argv(
            "agent-a1.scope",
            "vivarium.slice",
            "noncehex",
            "a1",
            &command,
            false,
            None,
            &ScopeLimits::default(),
        );
        assert_eq!(
            argv[..9],
            [
                OsString::from("--user"),
                OsString::from("--scope"),
                OsString::from("--collect"),
                OsString::from("--slice=vivarium.slice"),
                OsString::from("--unit"),
                OsString::from("agent-a1.scope"),
                OsString::from("--setenv=VIVARIUM_OWNER_NONCE=noncehex"),
                OsString::from("--setenv=VIVARIUM_AGENT_ID=a1"),
                OsString::from("--"),
            ]
        );
        let tail: Vec<&[u8]> = argv[9..].iter().map(|arg| arg.as_bytes()).collect();
        assert_eq!(
            tail,
            [
                b"/bin/echo".as_slice(),
                b"$$HOME".as_slice(),
                b"a$$$$b".as_slice(),
                b"plain".as_slice(),
                b"\xff$$\xfe".as_slice(),
                b"".as_slice(),
            ]
        );
    }

    #[test]
    fn scope_argv_with_limits_wraps_scope_check() {
        let command: Vec<OsString> = vec![OsString::from("/bin/echo"), OsString::from("hi")];
        let limits = ScopeLimits {
            memory_max_bytes: Some(768 * 1024 * 1024),
            memory_swap_max_bytes: Some(0),
            cpu_max: Some((50_000, 100_000)),
            cpu_weight: Some(100),
        };
        let wrapper = OsString::from("/vivarium");
        let argv = scope_argv(
            "agent-a1.scope",
            "vivarium.slice",
            "noncehex",
            "a1",
            &command,
            true,
            Some(&wrapper),
            &limits,
        );
        assert!(
            argv.iter().any(|a| a == "--property=MemoryMax=805306368"),
            "{argv:?}"
        );
        assert!(
            !argv
                .iter()
                .any(|a| a.as_bytes().starts_with(b"--property=MemoryHigh=")),
            "{argv:?}"
        );
        assert!(
            argv.iter().any(|a| a == "--property=MemorySwapMax=0"),
            "{argv:?}"
        );
        assert!(
            argv.iter().any(|a| a == "--property=CPUQuota=50%"),
            "{argv:?}"
        );
        assert!(
            argv.iter()
                .any(|a| a == "--property=CPUQuotaPeriodSec=100000us"),
            "{argv:?}"
        );
        assert!(
            argv.iter().any(|a| a == "--property=CPUWeight=100"),
            "{argv:?}"
        );
        assert!(
            argv.iter()
                .any(|a| a == "--setenv=VIVARIUM_LIMIT_MEMORY_MAX=805306368"),
            "{argv:?}"
        );
        let sep = argv.iter().position(|a| a == "--").unwrap();
        let tail: Vec<&[u8]> = argv[sep + 1..].iter().map(|a| a.as_bytes()).collect();
        assert_eq!(
            tail,
            [
                b"/vivarium".as_slice(),
                b"--vivarium-scope-check".as_slice(),
                b"--".as_slice(),
                b"/bin/echo".as_slice(),
                b"hi".as_slice(),
            ]
        );
    }

    #[test]
    fn limits_from_reply_absent_is_default_and_present_parses() {
        // Old daemon reply without the additive fields: no limits,
        // direct payload path unchanged.
        assert_eq!(ScopeLimits::from_reply(&json!({})), ScopeLimits::default());
        let limits = ScopeLimits::from_reply(&json!({
            "memory_max_bytes": 805306368u64,
            "cpu_max": [50_000u64, 100_000u64],
            "cpu_weight": 100u64,
        }));
        assert_eq!(limits.memory_max_bytes, Some(805_306_368));
        assert_eq!(limits.cpu_max, Some((50_000, 100_000)));
        assert_eq!(limits.cpu_weight, Some(100));
        assert!(limits.any());
    }
}
