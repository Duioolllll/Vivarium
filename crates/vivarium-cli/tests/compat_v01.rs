//! v0.1 public-interface compatibility pins (D84).
//!
//! Fixtures under `tests/fixtures/compat_v01/` were extracted from the `v0.1`
//! tag (source of truth); every line carries its v0.1 `file:line` reference.
//! These tests compare the CURRENT tree against the fixtures: additions are
//! allowed, removals/renames/meaning changes must fail. Intended changes go
//! through `docs/v0.2/COMPATIBILITY.md` (record + fixture update, PM approval).
//!
//! Runtime-pinned where feasible by spawning the built binary with no daemon
//! (`--help`/`--version`, clap exit 2, `doctor`, `init`/`config` usage exits)
//! or against a fake socket server in a private temp dir (D78). Everything
//! else is pinned by source extraction from the current tree (see
//! COMPATIBILITY.md for the per-surface method).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde_json::{json, Value};
use tempfile::{tempdir, TempDir};
use vivarium_core::config::{
    Config, ResourceSource, TimeoutPolicy, Tokens, GLOBAL_PATH, REPO_PATH,
};
use vivarium_core::{AgentId, OwnershipRecord, Priority};
use vivarium_daemon::{RpcError, GATE_TEMPFAIL};

const FIXTURE_FILES: &[&str] = &[
    "agent_view_fields.txt",
    "cli_subcommands.txt",
    "cli_flags.txt",
    "cli_values.txt",
    "config_global_keys.txt",
    "config_global_only_keys.txt",
    "config_repo_keys.txt",
    "doctor_checks.txt",
    "doctor_format.txt",
    "env_vars.txt",
    "error_texts.txt",
    "exit_codes.txt",
    "names.txt",
    "ownership_record_json.txt",
    "rpc_error_codes.txt",
    "rpc_methods.txt",
    "rpc_response_samples.txt",
    "sqlite_v6.txt",
];

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/compat_v01")
}

fn fixture_items(name: &str) -> Vec<String> {
    let path = fixture_dir().join(name);
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.split('\t').next().unwrap().trim().to_owned())
        .collect()
}

fn fixture_set(name: &str) -> BTreeSet<String> {
    fixture_items(name).into_iter().collect()
}

fn names_map() -> BTreeMap<String, String> {
    fixture_items("names.txt")
        .into_iter()
        .map(|line| {
            let (key, value) = line.split_once('=').expect("names.txt line key=value");
            (key.to_owned(), value.to_owned())
        })
        .collect()
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn repo_file(rel: &str) -> String {
    let path = repo_root().join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

fn collect_rs(dir: &Path, under_src: bool, out: &mut Vec<PathBuf>) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs(
                &path,
                under_src || path.file_name().is_some_and(|n| n == "src"),
                out,
            );
        } else if under_src && path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// Concatenated current-tree product sources (`crates/*/src/**/*.rs`).
fn product_sources() -> String {
    let mut files = Vec::new();
    collect_rs(&repo_root().join("crates"), false, &mut files);
    files.sort();
    let mut text = String::new();
    for file in files {
        text.push_str(&fs::read_to_string(&file).unwrap_or_default());
        text.push('\n');
    }
    text
}

fn daemon_dispatch_sources() -> String {
    let mut text = repo_file("crates/vivarium-daemon/src/engine.rs");
    text.push_str(&repo_file("crates/vivarium-daemon/src/engine/work.rs"));
    text.push_str(&repo_file(
        "crates/vivarium-daemon/src/engine/work/dispatch.rs",
    ));
    text
}

fn vivarium() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_vivarium"));
    command
        .env_remove("VIVARIUM_AGENT_ID")
        .env_remove("VIVARIUM_PREPARING_TOKEN")
        .env_remove("VIVARIUM_OWNER_TOKEN")
        .stdin(Stdio::null());
    command
}

fn run_output(args: &[&str]) -> Output {
    vivarium().args(args).output().expect("run vivarium")
}

/// Whole-token flag match, so `--prio` does not match `--priority`.
fn help_has_flag(help: &str, flag: &str) -> bool {
    help.split_whitespace().any(|token| token == flag)
}

fn help_for(subcommand: Option<&str>) -> String {
    let mut args: Vec<&str> = Vec::new();
    if let Some(sub) = subcommand {
        args.push(sub);
    }
    args.push("--help");
    let output = run_output(&args);
    assert_eq!(
        output.status.code(),
        Some(0),
        "help for {args:?} stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

struct PrivateEnv {
    _dir: TempDir,
    runtime: PathBuf,
    config: PathBuf,
    state: PathBuf,
    home: PathBuf,
    cwd: PathBuf,
}

fn private_env() -> PrivateEnv {
    let dir = tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let make = |name: &str| {
        let path = root.join(name);
        fs::create_dir_all(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    };
    let home = make("home");
    let runtime = make("runtime");
    let config = make("config");
    let state = make("state");
    let cwd = make("cwd");
    PrivateEnv {
        _dir: dir,
        runtime,
        config,
        state,
        home,
        cwd,
    }
}

impl PrivateEnv {
    fn command(&self) -> Command {
        let mut command = vivarium();
        command
            .env("HOME", &self.home)
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("XDG_CONFIG_HOME", &self.config)
            .env("XDG_STATE_HOME", &self.state)
            .current_dir(&self.cwd);
        command
    }

    fn socket_path(&self) -> PathBuf {
        self.runtime.join(&names_map()["daemon_socket_name"])
    }
}

/// Serve one RPC request on a fake socket; replies via `reply(request)`.
/// Polls accept() so a binary going elsewhere cannot hang the test forever.
fn serve_once<F>(listener: UnixListener, reply: F) -> thread::JoinHandle<Option<Value>>
where
    F: FnOnce(&Value) -> Value + Send + 'static,
{
    thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let request: Value = serde_json::from_str(&line).unwrap();
                    let response = reply(&request);
                    writeln!(stream, "{response}").unwrap();
                    return Some(request);
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return None;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("fake server accept: {err}"),
            }
        }
    })
}

fn approx(actual: f64, expected: f64, what: &str) {
    assert!(
        (actual - expected).abs() < 1e-12,
        "{what}: expected {expected}, got {actual}"
    );
}

#[test]
fn fixtures_are_sorted_and_carry_v01_source_refs() {
    for name in FIXTURE_FILES {
        let path = fixture_dir().join(name);
        let text = fs::read_to_string(&path).unwrap();
        let items = fixture_items(name);
        assert!(!items.is_empty(), "{name} is empty");
        let mut sorted = items.clone();
        sorted.sort();
        assert_eq!(items, sorted, "{name} items must be sorted");
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            assert!(
                line.contains("\t# v0.1 crates/"),
                "{name} line lacks a v0.1 source ref: {line}"
            );
        }
    }
}

#[test]
fn cli_subcommands_still_exist() {
    let help = help_for(None);
    let mut commands = BTreeSet::new();
    let mut in_commands = false;
    for line in help.lines() {
        if line.starts_with("Commands:") {
            in_commands = true;
            continue;
        }
        if in_commands && line.starts_with("Options:") {
            break;
        }
        if in_commands {
            if let Some(first) = line.split_whitespace().next() {
                commands.insert(first.to_owned());
            }
        }
    }
    for item in fixture_set("cli_subcommands.txt") {
        if item == "__shim" {
            continue; // hidden from --help; pinned below
        }
        assert!(
            commands.contains(&item),
            "subcommand {item} gone from --help"
        );
    }
    assert!(commands.contains("help"), "clap help subcommand gone");
    let shim_help = String::from_utf8(run_output(&["__shim", "--help"]).stdout).unwrap();
    for flag in ["--config", "--agent", "--name"] {
        assert!(help_has_flag(&shim_help, flag), "__shim help lacks {flag}");
    }
}

#[test]
fn cli_flags_still_exist() {
    let mut by_sub: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for item in fixture_items("cli_flags.txt") {
        let (sub, flag) = item.split_once(' ').expect("flag line '<sub> <flag>'");
        by_sub
            .entry(sub.to_owned())
            .or_default()
            .push(flag.to_owned());
    }
    for (sub, flags) in &by_sub {
        let help = if sub == "(root)" {
            help_for(None)
        } else {
            help_for(Some(sub))
        };
        for flag in flags {
            assert!(
                help_has_flag(&help, flag),
                "{sub} --help lacks flag token {flag}:\n{help}"
            );
        }
    }
}

#[test]
fn cli_enum_values_still_exist() {
    for item in fixture_items("cli_values.txt") {
        let (sub, flag_value) = item.split_once(' ').expect("value line");
        let (flag, value) = flag_value.split_once('=').expect("flag=value");
        let help = help_for(Some(sub));
        assert!(help_has_flag(&help, flag), "{sub} --help lacks {flag}");
        assert!(
            help.contains(value),
            "{sub} --help lacks value {value} for {flag}:\n{help}"
        );
    }
    // Invalid enum values are clap parse errors (exit 2) before any daemon use.
    for args in [
        &["run", "codex", "--prio", "other"][..],
        &["gate", "--class", "other", "--", "cargo"][..],
        &["init", "--policy", "other"][..],
    ] {
        let output = run_output(args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?} must be a usage error"
        );
    }
}

#[test]
fn cli_required_args_and_usage_errors_unchanged() {
    for args in [
        &["frobnicate"][..],
        &["restore", "a3f2"][..],
        &["restore", "a3f2", "--cp", "0"][..],
        &["gate", "--class", "build"][..],
        &["attach"][..],
        &["stop"][..],
        &["run"][..],
        &["event"][..],
        &["run", "codex", "--memory-reserve", "2T"][..],
        &["run", "codex", "--cpu-weight", "10001"][..],
    ] {
        let output = run_output(args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?} must stay a clap usage error (2), stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn exit_codes_runtime_cases() {
    assert_eq!(run_output(&["--help"]).status.code(), Some(0));
    assert_eq!(run_output(&["--version"]).status.code(), Some(0));
    // init without a policy in non-interactive mode: usage, exit 2, no writes.
    let env = private_env();
    let output = env
        .command()
        .args(["init", "--non-interactive"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    // config --edit needs a terminal.
    let output = env.command().args(["config", "--edit"]).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn exit_code_constants_and_passthroughs_unchanged() {
    let codes = fixture_set("exit_codes.txt");
    for expected in ["0 success", "1 error", "2 usage", "75 gate_tempfail"] {
        assert!(codes.contains(expected), "exit_codes.txt lacks {expected}");
    }
    assert_eq!(GATE_TEMPFAIL, 75);
    assert_eq!(vivarium_core::gate::EX_TEMPFAIL, 75);
    // Source-pinned passthroughs (running them needs a tty/daemon child):
    // gate propagates the child exit code, 128+signal when killed by a signal,
    // and attach returns the daemon-reported exit_code.
    let gate = repo_file("crates/vivarium-cli/src/gate.rs");
    assert!(
        gate.contains(".code()"),
        "gate child-code passthrough changed"
    );
    assert!(
        gate.contains("128 + status.signal()"),
        "gate signal exit 128+<signal> changed"
    );
    let main = repo_file("crates/vivarium-cli/src/main.rs");
    assert!(
        main.contains("response[\"exit_code\"]"),
        "attach exit-code passthrough changed"
    );
}

const ALL_GLOBAL_KEYS: &[&str] = &[
    "admission.backfill_limit",
    "admission.default_estimate_mb",
    "admission.dynamic_headroom",
    "admission.estimate_gamma",
    "admission.estimate_min_mb",
    "admission.estimate_quantile",
    "admission.hard_limit_factor",
    "admission.headroom",
    "admission.headroom_min_mb",
    "admission.max_agents",
    "admission.pressure_beta",
    "agents.*.cmd",
    "agents.*.cpu_max",
    "agents.*.cpu_weight",
    "agents.*.hooks",
    "agents.*.memory_max_mb",
    "agents.*.memory_reserve_mb",
    "agents.*.priority",
    "allow_eviction_without_checkpoint",
    "external.docker.match",
    "external.docker.reserve_mb",
    "gate.build.fail_open",
    "gate.build.match",
    "gate.build.max_wait_s",
    "gate.build.timeout_policy",
    "gate.build.tokens",
    "history.bound_cap_fraction",
    "history.limited_growth",
    "history.limited_ttl_days",
    "history.limited_ttl_runs",
    "history.relax_clean_runs",
    "history.relax_factor",
    "pressure.cpu.psi_some_avg10",
    "pressure.cpu.thaw_after_s",
    "pressure.memory.psi_full_avg10",
    "pressure.memory.psi_some_avg10",
    "pressure.memory.throttle_max_s",
    "scheduler.workers",
    "worktree.copy_untracked",
];

#[test]
fn config_global_keys_parse_with_same_meaning() {
    assert_eq!(
        fixture_set("config_global_keys.txt"),
        ALL_GLOBAL_KEYS.iter().map(|s| s.to_string()).collect(),
        "config_global_keys.txt drifted from the exercised key list"
    );
    // Distinctive non-default values for every v0.1 global key. A renamed or
    // removed key fails parsing (deny_unknown_fields); a type/meaning change
    // fails the field assertions below.
    let toml = r#"
allow_eviction_without_checkpoint = true
[admission]
headroom = 0.21
dynamic_headroom = true
headroom_min_mb = 123
pressure_beta = 0.25
default_estimate_mb = 1600
estimate_quantile = 0.95
estimate_gamma = 1.1
estimate_min_mb = 1100
max_agents = 3
backfill_limit = 2
hard_limit_factor = 1.7
[scheduler]
workers = 3
[pressure.memory]
psi_some_avg10 = 11.0
psi_full_avg10 = 6.0
throttle_max_s = 7
[pressure.cpu]
psi_some_avg10 = 41.0
thaw_after_s = 31
[gate.build]
tokens = 3
max_wait_s = 42
timeout_policy = "retryable"
fail_open = false
match = ["cargo *"]
[external.docker]
match = ["docker run *"]
reserve_mb = 3000
[agents.codex]
cmd = "codex-compat"
hooks = "codex-notify"
memory_reserve_mb = 111
memory_max_mb = 222
cpu_weight = 123
cpu_max = "150%"
priority = "background"
[agents.custom]
cmd = "custom"
[history]
limited_ttl_days = 8
limited_ttl_runs = 6
limited_growth = 1.3
bound_cap_fraction = 0.4
relax_factor = 0.7
relax_clean_runs = 4
[worktree]
copy_untracked = [".env.compat"]
"#;
    let config = Config::from_toml(Some(toml), None).expect("v0.1 global keys must parse");
    approx(config.admission.headroom, 0.21, "admission.headroom");
    assert!(config.admission.dynamic_headroom);
    assert_eq!(config.admission.headroom_min_mb, 123);
    approx(
        config.admission.pressure_beta,
        0.25,
        "admission.pressure_beta",
    );
    assert_eq!(config.admission.default_estimate_mb, 1600);
    approx(
        config.admission.estimate_quantile,
        0.95,
        "admission.estimate_quantile",
    );
    approx(
        config.admission.estimate_gamma,
        1.1,
        "admission.estimate_gamma",
    );
    assert_eq!(config.admission.estimate_min_mb, 1100);
    assert_eq!(config.admission.max_agents, 3);
    assert_eq!(config.admission.backfill_limit, 2);
    approx(
        config.admission.hard_limit_factor,
        1.7,
        "admission.hard_limit_factor",
    );
    assert_eq!(config.scheduler.workers, 3);
    approx(
        config.pressure.memory.psi_some_avg10,
        11.0,
        "pressure.memory.psi_some",
    );
    approx(
        config.pressure.memory.psi_full_avg10,
        6.0,
        "pressure.memory.psi_full",
    );
    assert_eq!(config.pressure.memory.throttle_max_s, 7);
    approx(
        config.pressure.cpu.psi_some_avg10,
        41.0,
        "pressure.cpu.psi_some",
    );
    assert_eq!(config.pressure.cpu.thaw_after_s, 31);
    assert_eq!(config.gate.build.tokens, Tokens::Fixed(3));
    assert_eq!(config.gate.build.max_wait_s, 42);
    assert_eq!(config.gate.build.timeout_policy, TimeoutPolicy::Retryable);
    assert!(!config.gate.build.fail_open);
    assert_eq!(config.gate.build.patterns, ["cargo *"]);
    assert_eq!(config.external.docker.patterns, ["docker run *"]);
    assert_eq!(config.external.docker.reserve_mb, 3000);
    let codex = &config.agents["codex"];
    assert_eq!(codex.cmd, "codex-compat");
    assert_eq!(codex.hooks.as_deref(), Some("codex-notify"));
    assert_eq!(codex.memory_reserve_mb, Some(111));
    assert_eq!(codex.memory_max_mb, Some(222));
    assert_eq!(codex.cpu_weight, Some(123));
    assert_eq!(codex.cpu_max.as_ref().unwrap().cores(), Ok(1.5));
    assert_eq!(codex.priority, Some(Priority::Background));
    assert_eq!(config.agents["custom"].cmd, "custom");
    assert_eq!(config.history.limited_ttl_days, 8);
    assert_eq!(config.history.limited_ttl_runs, 6);
    approx(config.history.limited_growth, 1.3, "history.limited_growth");
    approx(
        config.history.bound_cap_fraction,
        0.4,
        "history.bound_cap_fraction",
    );
    approx(config.history.relax_factor, 0.7, "history.relax_factor");
    assert_eq!(config.history.relax_clean_runs, 4);
    assert_eq!(config.worktree.copy_untracked, [".env.compat"]);
    assert!(config.allow_eviction_without_checkpoint);
}

#[test]
fn config_defaults_and_paths_unchanged() {
    let names = names_map();
    assert_eq!(GLOBAL_PATH, names["global_config_relpath"]);
    assert_eq!(REPO_PATH, names["repo_config_relpath"]);
    let config = Config::default();
    approx(
        config.admission.headroom,
        0.15,
        "default admission.headroom",
    );
    assert_eq!(config.admission.default_estimate_mb, 1500);
    assert_eq!(config.admission.max_agents, 8);
    assert_eq!(config.admission.backfill_limit, 3);
    assert_eq!(config.scheduler.workers, 4);
    assert_eq!(config.pressure.memory.throttle_max_s, 5);
    assert_eq!(config.gate.build.max_wait_s, 90);
    assert_eq!(config.gate.build.tokens, Tokens::AUTO);
    assert_eq!(Tokens::AUTO.resolve(8), 2);
    assert!(config.gate.build.patterns.contains(&"cargo *".to_owned()));
    assert_eq!(config.worktree.copy_untracked, [".env", ".env.local"]);
    assert!(!config.allow_eviction_without_checkpoint);
    assert_eq!(config.history.limited_ttl_days, 7);
    let codex = &config.agents["codex"];
    assert_eq!(codex.cmd, "codex");
    assert_eq!(codex.hooks.as_deref(), Some("codex-notify"));
}

#[test]
fn config_repo_keys_keep_their_clamping_meaning() {
    let repo_keys = fixture_set("config_repo_keys.txt");
    for expected in [
        "agents.*.cpu_max",
        "agents.*.memory_max_mb",
        "agents.*.memory_reserve_mb",
        "external.docker.match",
        "external.docker.reserve_mb",
        "gate.build.match",
        "gate.build.max_wait_s",
        "worktree.copy_untracked",
    ] {
        assert!(
            repo_keys.contains(expected),
            "repo fixture lacks {expected}"
        );
    }
    let global = r#"
[agents.custom]
cmd = "custom"
memory_max_mb = 2000
cpu_max = "130%"
[gate.build]
max_wait_s = 30
[external.docker]
reserve_mb = 3000
"#;
    let repo = r#"
[agents.custom]
memory_reserve_mb = 500
memory_max_mb = 1500
cpu_max = 1
[gate.build]
match = ["make *"]
max_wait_s = 10
[external.docker]
match = ["podman run *"]
reserve_mb = 4000
[worktree]
copy_untracked = [".env.repo"]
"#;
    let config = Config::from_toml(Some(global), Some(repo)).unwrap();
    // Repo may only tighten: gate wait is the min, docker reserve the max,
    // patterns union, agent caps clamp down and are sourced from the repo.
    assert_eq!(config.gate.build.max_wait_s, 10);
    assert!(config.gate.build.patterns.contains(&"cargo *".to_owned()));
    assert!(config.gate.build.patterns.contains(&"make *".to_owned()));
    assert_eq!(config.external.docker.reserve_mb, 4000);
    assert!(config
        .external
        .docker
        .patterns
        .contains(&"docker build *".to_owned()));
    assert!(config
        .external
        .docker
        .patterns
        .contains(&"podman run *".to_owned()));
    let custom = &config.agents["custom"];
    assert_eq!(custom.memory_reserve_mb, Some(500));
    assert_eq!(custom.memory_max_mb, Some(1500));
    assert_eq!(custom.cpu_max.as_ref().unwrap().cores(), Ok(1.0));
    let sources = config.resource_sources("custom");
    assert_eq!(sources.memory_reserve, ResourceSource::Repo);
    assert_eq!(sources.memory_max, ResourceSource::Repo);
    assert_eq!(sources.cpu_max, ResourceSource::Repo);
    assert_eq!(config.worktree.copy_untracked, [".env.repo"]);
}

#[test]
fn config_global_only_repo_keys_are_rejected() {
    let snippets: BTreeMap<&str, &str> = [
        ("admission.headroom", "admission.headroom = 0.2"),
        ("admission.max_agents", "admission.max_agents = 2"),
        (
            "agents.brand-new.memory_max_mb",
            "agents.brand-new.memory_max_mb = 128",
        ),
        ("agents.codex.cmd", "agents.codex.cmd = 'other'"),
        ("agents.codex.cpu_weight", "agents.codex.cpu_weight = 10"),
        ("agents.codex.hooks", "agents.codex.hooks = 'other'"),
        (
            "agents.codex.priority",
            "agents.codex.priority = 'background'",
        ),
        (
            "allow_eviction_without_checkpoint",
            "allow_eviction_without_checkpoint = true",
        ),
        ("gate.build.fail_open", "gate.build.fail_open = false"),
        (
            "gate.build.timeout_policy",
            "gate.build.timeout_policy = 'retryable'",
        ),
        ("gate.build.tokens", "gate.build.tokens = 2"),
        ("history.limited_ttl_days", "history.limited_ttl_days = 2"),
        ("pressure.cpu.thaw_after_s", "pressure.cpu.thaw_after_s = 1"),
        (
            "pressure.memory.psi_some_avg10",
            "pressure.memory.psi_some_avg10 = 1",
        ),
        ("scheduler.workers", "scheduler.workers = 1"),
    ]
    .into_iter()
    .collect();
    assert_eq!(
        fixture_set("config_global_only_keys.txt"),
        snippets
            .keys()
            .map(|s| s.to_string())
            .collect::<BTreeSet<_>>(),
        "global-only fixture drifted from the exercised snippets"
    );
    for (key, snippet) in &snippets {
        let err = Config::from_toml(None, Some(snippet)).unwrap_err();
        assert!(
            err.to_string()
                .contains("can only be set in the global config"),
            "repo {key} must stay global-only, got: {err}"
        );
    }
    // Unknown keys stay errors in both layers.
    assert!(Config::from_toml(Some("[admission]\nheadrom = 0.2"), None).is_err());
    let err = Config::from_toml(None, Some("agents.codex.memory_max_mib = 128")).unwrap_err();
    assert!(
        err.to_string().contains("unknown repo config key"),
        "repo unknown key message changed: {err}"
    );
}

#[test]
fn config_rejects_same_invalid_values() {
    let err = Config::from_toml(Some("agents.codex.memory_max_mb = 63"), None).unwrap_err();
    assert!(
        err.to_string().contains("must be at least 64 MiB"),
        "memory_max_mb minimum changed: {err}"
    );
    let err = Config::from_toml(Some("agents.codex.cpu_max = '4%'"), None).unwrap_err();
    assert!(
        err.to_string().contains("0.05 cores (5%)"),
        "cpu_max minimum changed: {err}"
    );
    let err = Config::from_toml(Some("[gate.build]\nfail_open = true"), None).unwrap_err();
    assert_eq!(err.to_string(), "gate.build.fail_open must be false");
}

#[test]
fn rpc_methods_present_in_dispatch() {
    let dispatch = daemon_dispatch_sources();
    for method in fixture_set("rpc_methods.txt") {
        let quoted = format!("\"{method}\"");
        let as_arm = dispatch.contains(&format!("{quoted} =>"))
            || dispatch.contains(&format!("{quoted} |"))
            || dispatch.contains(&format!("| {quoted}"));
        assert!(
            as_arm,
            "RPC method {method} no longer dispatched (source pin)"
        );
    }
}

#[test]
fn rpc_error_codes_unchanged() {
    let codes = fixture_set("rpc_error_codes.txt");
    let expected: BTreeSet<String> = [
        "-32000 domain",
        "-32001 busy",
        "-32002 timeout",
        "-32600 invalid_request",
        "-32601 method_not_found",
        "-32602 invalid_params",
        "-32603 scheduler_unavailable",
        "-32700 parse_error",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    assert_eq!(codes, expected);
    let sources = product_sources();
    for item in &codes {
        let (code, _) = item.split_once(' ').unwrap();
        assert!(
            sources.contains(code),
            "RPC error code {code} gone from sources"
        );
    }
    // Behavioural pin of the two classified codes.
    let busy = RpcError {
        code: -32001,
        message: "busy".into(),
        data: None,
    };
    assert!(busy.is_busy() && !busy.is_timeout());
    let timeout = RpcError {
        code: -32002,
        message: "timeout".into(),
        data: None,
    };
    assert!(timeout.is_timeout() && !timeout.is_busy());
    let domain = RpcError {
        code: -32000,
        message: "domain".into(),
        data: None,
    };
    assert!(!domain.is_busy() && !domain.is_timeout());
}

#[test]
fn runtime_ls_uses_socket_path_and_rpc_method() {
    let env = private_env();
    let listener = UnixListener::bind(env.socket_path()).unwrap();
    let server = serve_once(
        listener,
        |request| json!({"jsonrpc":"2.0","id":request["id"],"result":[]}),
    );
    let output = env.command().args(["ls"]).output().unwrap();
    let request = server
        .join()
        .unwrap()
        .expect("daemon socket never contacted");
    assert_eq!(request["method"], "ls");
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("ID"), "ls header changed:\n{stdout}");
}

#[test]
fn runtime_event_reads_agent_id_from_env() {
    let env = private_env();
    let listener = UnixListener::bind(env.socket_path()).unwrap();
    let server = serve_once(
        listener,
        |request| json!({"jsonrpc":"2.0","id":request["id"],"result":{}}),
    );
    let output = env
        .command()
        .env("VIVARIUM_AGENT_ID", "compat-agent-42")
        .args(["event", "running"])
        .output()
        .unwrap();
    let request = server
        .join()
        .unwrap()
        .expect("event never reached the socket");
    assert_eq!(request["method"], "event");
    assert_eq!(request["params"]["id"], "compat-agent-42");
    assert_eq!(request["params"]["kind"], "running");
    assert_eq!(output.status.code(), Some(0));
}

#[test]
fn runtime_run_params_and_daemon_error_exit() {
    let env = private_env();
    let listener = UnixListener::bind(env.socket_path()).unwrap();
    let server = serve_once(listener, |request| {
        json!({"jsonrpc":"2.0","id":request["id"],
               "error":{"code":-32000,"message":"compat capacity reached"}})
    });
    let output = env
        .command()
        .args([
            "run",
            "codex",
            "--prio",
            "background",
            "--memory-reserve",
            "3000",
            "--memory-max",
            "4GiB",
            "--cpu-max",
            "150%",
            "--cpu-weight",
            "1000",
        ])
        .output()
        .unwrap();
    let request = server
        .join()
        .unwrap()
        .expect("run never reached the socket");
    assert_eq!(request["method"], "run");
    let params = &request["params"];
    assert_eq!(params["agent"], "codex");
    assert_eq!(params["priority"], "background");
    let priority: Priority = serde_json::from_value(params["priority"].clone()).unwrap();
    assert_eq!(priority, Priority::Background);
    assert_eq!(params["memory_reserve_bytes"], 3000 * vivarium_core::MIB);
    assert_eq!(params["memory_max_bytes"], 4096 * vivarium_core::MIB);
    assert_eq!(params["cpu_weight"], 1000);
    let cpu_max = params["cpu_max"].as_f64().unwrap();
    assert!(
        (cpu_max - 1.5).abs() < 1e-12,
        "cpu_max param changed: {cpu_max}"
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("compat capacity reached"));
}

#[test]
fn runtime_gate_timeout_exits_75() {
    let env = private_env();
    let listener = UnixListener::bind(env.socket_path()).unwrap();
    let server = serve_once(listener, |request| {
        json!({"jsonrpc":"2.0","id":request["id"],
               "result":{"status":"timed_out","stderr":"compat timeout\n"}})
    });
    let marker = env.cwd.join("ran");
    let output = env
        .command()
        .args(["gate", "--class", "build", "--", "touch"])
        .arg(&marker)
        .output()
        .unwrap();
    let request = server
        .join()
        .unwrap()
        .expect("gate never reached the socket");
    assert_eq!(request["method"], "gate.acquire");
    assert_eq!(output.status.code(), Some(75));
    assert!(String::from_utf8_lossy(&output.stderr).contains("compat timeout"));
    assert!(!marker.exists(), "timed-out gate command must not run");
}

#[test]
fn names_match_runtime_and_sources() {
    let names = names_map();
    // Runtime constants.
    assert_eq!(GLOBAL_PATH, names["global_config_relpath"]);
    assert_eq!(REPO_PATH, names["repo_config_relpath"]);
    assert_eq!(vivarium_sys::tmux::AGENT_ENV, "VIVARIUM_AGENT_ID");
    assert_eq!(vivarium_sys::tmux::OWNER_ENV, "VIVARIUM_OWNER_TOKEN");

    // Source pins (current tree must still contain the v0.1 spellings).
    let integration = repo_file("crates/vivarium-daemon/src/integration.rs");
    for needle in [
        format!("join(\"{}\")", names["daemon_socket_name"]),
        format!("join(\"{}\")", names["runtime_dir_name"]),
        format!("join(\"{}\")", names["state_dir_name"]),
        format!("\"{}\"", names["config_relpath"]),
        format!("join(\"{}\")", names["shim_dir_name"]),
        "codex-notify-".to_owned(),
    ] {
        assert!(
            integration.contains(&needle),
            "integration.rs lacks {needle}"
        );
    }
    let engine = repo_file("crates/vivarium-daemon/src/engine.rs");
    assert!(
        engine.contains(&format!("\"{}\"", names["agent_state_file"])),
        "agent state file name changed"
    );
    let cgroup = repo_file("crates/vivarium-sys/src/cgroup.rs");
    assert!(cgroup.contains(&format!("\"{}\"", names["slice"])));
    let tmux = repo_file("crates/vivarium-sys/src/tmux.rs");
    for needle in [
        "agent-{agent}".to_owned(),
        "agent-{agent}.scope".to_owned(),
        format!("SOCKET_NAME: &str = \"{}\"", names["tmux_socket_name"]),
        format!("\"{}\"", names["pane_entrypoint"]),
        "tmux-{}".to_owned(),
        // D93: the slice name is threaded from the trusted global
        // config (default `vivarium.slice`, pinned in cgroup.rs above);
        // tmux.rs formats `--slice={slice}` instead of a literal.
        "--slice={slice}".to_owned(),
    ] {
        assert!(tmux.contains(&needle), "tmux.rs lacks {needle}");
    }
    let service = repo_file("crates/vivarium-cli/src/init/service.rs");
    assert!(service.contains(&format!("\"{}\"", names["systemd_unit"])));
    let unit = repo_file("crates/vivarium-cli/systemd/vivarium.service");
    assert!(
        unit.contains(&names["systemd_exec"]),
        "systemd ExecStart changed:\n{unit}"
    );
    assert!(unit.contains("Delegate=yes"));
    assert!(unit.contains("WantedBy=default.target"));
}

#[test]
fn env_vars_present_in_product_sources() {
    let sources = product_sources();
    for var in fixture_set("env_vars.txt") {
        assert!(
            sources.contains(&format!("\"{var}\"")),
            "env var {var} no longer read/set in product sources (source pin)"
        );
    }
}

const DOCTOR_REQUIRED_ORDER: &[&str] = &[
    "cgroup v2",
    "delegated (mem/pids/cpu/io)",
    "memory.reclaim",
    "PSI",
    "admission memory",
    "admission total",
    "tmux",
    "git",
    "inside git repo",
    "process control",
    "daemon socket",
];

#[test]
fn doctor_output_shape_unchanged() {
    let fixture = fixture_set("doctor_checks.txt");
    let required: BTreeSet<String> = fixture
        .iter()
        .filter_map(|item| {
            item.split_once(' ')
                .and_then(|(kind, rest)| (kind == "required").then_some(rest.to_owned()))
        })
        .collect();
    assert_eq!(
        required,
        DOCTOR_REQUIRED_ORDER
            .iter()
            .map(|s| s.to_string())
            .collect::<BTreeSet<_>>(),
        "doctor fixture required set drifted"
    );
    for optional in ["optional admission fallback", "optional agent degraded"] {
        assert!(
            fixture.contains(optional),
            "doctor fixture lacks {optional}"
        );
    }

    let env = private_env();
    let output = env.command().args(["doctor"]).output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "doctor must exit 0 without a daemon"
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    let mut at = 0usize;
    for prefix in DOCTOR_REQUIRED_ORDER {
        let found = lines[at..]
            .iter()
            .position(|line| line.starts_with(prefix))
            .unwrap_or_else(|| {
                panic!("doctor line {prefix:?} missing after position {at}:\n{stdout}")
            });
        at += found + 1;
    }
    // Source pin for the two optional lines.
    let linux = repo_file("crates/vivarium-cli/src/linux.rs");
    assert!(linux.contains("admission fallback"));
    assert!(linux.contains("delegated control degraded"));
}

const V6_DDL: &str = "
CREATE TABLE agents (id TEXT PRIMARY KEY, record TEXT NOT NULL);
CREATE TABLE events (seq INTEGER PRIMARY KEY AUTOINCREMENT, json TEXT NOT NULL);
CREATE TABLE history (seq INTEGER PRIMARY KEY, signature TEXT NOT NULL, peak_bytes INTEGER NOT NULL, cpu_usec INTEGER NOT NULL, memory_source TEXT NOT NULL DEFAULT 'unknown', cpu_source TEXT NOT NULL DEFAULT 'unknown', outcome TEXT NOT NULL DEFAULT 'unknown', launch_seq INTEGER, memory_limit TEXT, finished_at INTEGER, sample_id TEXT);
CREATE INDEX history_signature ON history (signature, seq);
CREATE UNIQUE INDEX history_sample_id ON history (sample_id) WHERE sample_id IS NOT NULL;
CREATE TABLE agent_launches (seq INTEGER PRIMARY KEY, signature TEXT NOT NULL, binary TEXT, manual_max TEXT);
CREATE INDEX launches_command ON agent_launches (signature, binary, seq);
CREATE TABLE docker_reservations (id TEXT PRIMARY KEY, record TEXT NOT NULL);
CREATE TABLE builds (id TEXT PRIMARY KEY, record TEXT NOT NULL);
CREATE TABLE snapshots (agent TEXT NOT NULL, number INTEGER NOT NULL, ts TEXT NOT NULL, oid TEXT, status TEXT NOT NULL DEFAULT 'complete', PRIMARY KEY (agent, number));
CREATE TABLE restore_operations (seq INTEGER PRIMARY KEY, agent TEXT NOT NULL, request_id TEXT, target INTEGER NOT NULL, saved INTEGER NOT NULL, before_tree TEXT NOT NULL, after_tree TEXT NOT NULL, complete INTEGER NOT NULL DEFAULT 0, completion_seq INTEGER, after_index TEXT, preserved TEXT, UNIQUE (agent, request_id));
CREATE UNIQUE INDEX restore_pending ON restore_operations (agent) WHERE NOT complete;
CREATE TABLE restore_snapshots (agent TEXT NOT NULL, request_id TEXT NOT NULL, target INTEGER NOT NULL, saved INTEGER NOT NULL, PRIMARY KEY (agent, request_id));
CREATE TABLE pending_history (launch_seq INTEGER PRIMARY KEY, sample TEXT NOT NULL);
INSERT INTO history (signature, peak_bytes, cpu_usec) VALUES ('existing', 600, 95);
INSERT INTO agents (id, record) VALUES ('old-agent', '{\"id\":\"old-agent\",\"provider\":\"codex\",\"repo\":\"/repo\",\"state\":\"Done\",\"priority\":\"interactive\",\"estimate\":100,\"memory_max\":200}');
INSERT INTO events (json) VALUES ('{\"ts\":\"2026-01-01T00:00:00Z\",\"agent\":\"old-agent\",\"type\":\"running\"}');
PRAGMA user_version = 6;
";

fn sqlite_columns(fixture: &[String]) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut tables: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for item in fixture {
        if item.starts_with('@') || item.starts_with("__") {
            continue;
        }
        let (column, typ) = item.split_once('=').unwrap();
        let (table, name) = column.split_once('.').unwrap();
        tables
            .entry(table.to_owned())
            .or_default()
            .insert(name.to_owned(), typ.to_owned());
    }
    tables
}

#[test]
fn sqlite_v6_schema_still_in_store_source() {
    let fixture = fixture_items("sqlite_v6.txt");
    let mut store = repo_file("crates/vivarium-daemon/src/store.rs");
    for rel in [
        "schema",
        "reservations",
        "ownership",
        "restarts",
        "samples",
        "agents",
        "builds",
        "restores",
    ] {
        store.push_str(&repo_file(&format!(
            "crates/vivarium-daemon/src/store/{rel}.rs"
        )));
    }
    for (table, columns) in sqlite_columns(&fixture) {
        assert!(
            store.contains(&format!("CREATE TABLE IF NOT EXISTS {table}"))
                || store.contains(&format!("CREATE TABLE {table} ")),
            "table {table} gone from store source"
        );
        for (column, typ) in &columns {
            let shaped = store.contains(&format!("{column} {typ}"))
                || store.contains(&format!("\"{column}\""))
                || store.contains(&format!("ADD COLUMN {column} {typ}"));
            assert!(
                shaped,
                "column {table}.{column} {typ} gone from store source"
            );
        }
    }
    for item in fixture.iter().filter(|i| i.starts_with("@index ")) {
        let index = item.split(' ').nth(1).unwrap();
        assert!(
            store.contains(index),
            "index {index} gone from store source"
        );
    }
}

#[test]
fn sqlite_v6_database_migrates_forward() {
    let fixture = fixture_items("sqlite_v6.txt");
    let expected_version: i64 = fixture
        .iter()
        .find_map(|i| i.strip_prefix("__user_version__="))
        .unwrap()
        .parse()
        .unwrap();
    let env = private_env();
    let db_dir = env.state.join(&names_map()["state_dir_name"]);
    fs::create_dir_all(&db_dir).unwrap();
    fs::set_permissions(&db_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let db_path = db_dir.join(&names_map()["agent_state_file"]);
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(V6_DDL).unwrap();
    }

    // Start the real daemon against the private dirs only (D78); the v6
    // database must migrate forward at open, before it serves the socket.
    let mut child = env
        .command()
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let socket = env.socket_path();
    let mut started = false;
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            break;
        }
        if let Ok(mut stream) = UnixStream::connect(&socket) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            if writeln!(
                stream,
                "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"doctor\",\"params\":{{}}}}"
            )
            .is_ok()
            {
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                if reader.read_line(&mut line).is_ok() && line.contains("\"result\"") {
                    started = true;
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    // The seeded v0.1 agent must load and list before we stop the daemon.
    if started {
        let mut stream = UnixStream::connect(&socket).unwrap();
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        writeln!(
            stream,
            "{{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ls\",\"params\":{{}}}}"
        )
        .unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(
            line.contains("old-agent"),
            "seeded v0.1 agent missing from ls: {line}"
        );
    }
    // Always stop the daemon we started, whatever happened above.
    // SAFETY: SIGTERM to our own just-spawned child pid.
    unsafe {
        let _ = libc::kill(child.id() as i32, libc::SIGTERM);
    }
    let stop_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            _ if Instant::now() >= stop_deadline => {
                let _ = child.kill();
                break;
            }
            _ => thread::sleep(Duration::from_millis(25)),
        }
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        started,
        "private daemon never answered on its socket; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Superset check: v0.1 tables/columns/indexes survive with same types.
    let conn = Connection::open(&db_path).unwrap();
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    // Exact pin (not >=): migration must land on this version, no more,
    // no less. When A-6 takes the schema to 12, update this pin in the
    // same change that adds the migration.
    assert_eq!(
        version, 11,
        "user_version must be exactly 11 after migrating the v0.1 (v{expected_version}) fixture"
    );
    for (table, columns) in sqlite_columns(&fixture) {
        let mut stmt = conn
            .prepare(&format!("PRAGMA table_info({table})"))
            .unwrap();
        let actual: BTreeMap<String, String> = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(1)?, row.get::<_, String>(2)?))
            })
            .unwrap()
            .map(|row| {
                let (name, typ) = row.unwrap();
                (name, typ.to_uppercase())
            })
            .collect();
        for (column, typ) in &columns {
            assert_eq!(
                actual.get(column).map(String::as_str),
                Some(typ.as_str()),
                "table {table} column {column}: expected type {typ}, schema is {actual:?}"
            );
        }
    }
    let indexes: BTreeSet<String> = {
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'index'")
            .unwrap();
        stmt.query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    };
    for item in fixture.iter().filter(|i| i.starts_with("@index ")) {
        let index = item.split(' ').nth(1).unwrap();
        assert!(indexes.contains(index), "index {index} lost in migration");
    }
    let peak: i64 = conn
        .query_row(
            "SELECT peak_bytes FROM history WHERE signature = 'existing'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(peak, 600, "pre-migration row must survive");
    // The seeded v0.1 agent and event rows survive byte-for-byte.
    let agent_record: String = conn
        .query_row(
            "SELECT record FROM agents WHERE id = 'old-agent'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        agent_record,
        r#"{"id":"old-agent","provider":"codex","repo":"/repo","state":"Done","priority":"interactive","estimate":100,"memory_max":200}"#,
        "seeded v0.1 agent record changed by migration"
    );
    let event_json: String = conn
        .query_row("SELECT json FROM events", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        event_json, r#"{"ts":"2026-01-01T00:00:00Z","agent":"old-agent","type":"running"}"#,
        "seeded v0.1 event changed by migration"
    );
}

#[test]
fn ownership_record_json_serialization_unchanged() {
    let record = OwnershipRecord {
        agent: AgentId("a3f2".into()),
        owner_token: "0123456789abcdef0123456789abcdef-token".into(),
        tmux_socket: "/tmp/runtime/tmux.sock".into(),
        tmux_session: "agent-a3f2".into(),
        root_pid: 4242,
        root_start_ticks: 123456,
        cgroup: "/user.slice/vivarium.slice/agent-a3f2.scope/workload/agent/pane".into(),
        worktree: PathBuf::from("/tmp/worktrees/a3f2"),
    };
    let items = fixture_items("ownership_record_json.txt");
    assert_eq!(items.len(), 1);
    assert_eq!(
        serde_json::to_string(&record).unwrap(),
        items[0],
        "OwnershipRecord JSON serialization changed (golden fixture)"
    );
    // The golden JSON must round-trip back to the same record.
    let parsed: OwnershipRecord = serde_json::from_str(&items[0]).unwrap();
    assert_eq!(parsed, record);
}

#[test]
fn doctor_format_literals_unchanged() {
    let linux = repo_file("crates/vivarium-cli/src/linux.rs");
    for item in fixture_set("doctor_format.txt") {
        let needle = format!("\"{item}\"");
        assert!(
            linux.contains(&needle),
            "doctor format literal {item:?} gone from linux.rs (source pin)"
        );
    }
}

#[test]
fn rpc_doctor_response_keys_unchanged() {
    let engine = repo_file("crates/vivarium-daemon/src/engine.rs");
    for item in fixture_set("rpc_response_samples.txt") {
        let key = item.strip_prefix("doctor:").expect("doctor: prefix");
        assert!(
            engine.contains(&format!("\"{key}\":")),
            "doctor RPC response key {key} gone from engine.rs (source pin)"
        );
    }
}

#[test]
fn runtime_doctor_parses_daemon_doctor_response() {
    let env = private_env();
    let listener = UnixListener::bind(env.socket_path()).unwrap();
    let server = serve_once(listener, |request| {
        json!({"jsonrpc":"2.0","id":request["id"],"result":{
            "platform":{"cgroup2":true,"delegated_memory":false,"delegated_pids":false,
                        "delegated_cpu":false,"delegated_io":false,"memory_reclaim":false,
                        "cgroup_kill":false,"cgroup_freeze":false,"psi":true,"swap":false},
            "docker_unreachable":[],
            "degraded_agents":["a3f2"],
            "tmux":true,"git":true,"control":"process-group","admission":null
        }})
    });
    let output = env.command().args(["doctor"]).output().unwrap();
    let request = server
        .join()
        .unwrap()
        .expect("daemon socket never contacted");
    assert_eq!(request["method"], "doctor");
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("agent a3f2             delegated control degraded"),
        "degraded agent line changed:\n{stdout}"
    );
}

/// One full AgentView wire sample (every current field present).
fn agent_view_sample() -> Value {
    json!({
        "id": "a3f2",
        "agent": "codex",
        "state": "Done",
        "priority": "interactive",
        "memory_reserve_bytes": 0,
        "memory_max_bytes": 0,
        "cpu_weight": null,
        "cpu_max": null,
        "resource_sources": {},
        "memory_mb": 12,
        "memory_peak_mb": 40,
        "cpu_percent": 1.5,
        "processes": 3,
        "pressure": null,
        "outcome": "clean",
        "reason": null,
        "gate_position": null,
        "lingering_build_count": 0,
        "lingering_build_memory_mb": null
    })
}

#[test]
fn error_texts_unchanged() {
    // Source pins for the exact v0.1 user-visible error texts. The
    // placement_changed fixture line pins the CURRENT text on purpose:
    // v0.1 read `cgroup was replaced at {path}` (main cgroup.rs:164) and
    // v0.2 prepends `placement_changed:inode: ` — an intended, recorded
    // change (COMPATIBILITY.md), with the v0.1 substring preserved.
    let sources = product_sources();
    for item in fixture_set("error_texts.txt") {
        assert!(
            sources.contains(&item),
            "error text {item:?} gone from product sources"
        );
    }
    assert!(
        sources.contains("cgroup was replaced at {}"),
        "v0.1 placement_changed substring lost"
    );
    // Runtime pin: the exact init usage-error line on stderr.
    let env = private_env();
    let output = env
        .command()
        .args(["init", "--non-interactive"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            "vivarium: non-interactive init requires --policy conservative, balanced, or performance"
        ),
        "init usage error text changed:\n{stderr}"
    );
}

#[test]
fn agent_view_json_fields_unchanged() {
    // Serialize a fully-populated AgentView and pin the exact key set:
    // removing or renaming a field must fail here (additions are caught
    // too — update the fixture via COMPATIBILITY.md when intended).
    let view: vivarium_daemon::AgentView = serde_json::from_value(agent_view_sample()).unwrap();
    let encoded = serde_json::to_value(&view).unwrap();
    let keys: BTreeSet<String> = encoded.as_object().unwrap().keys().cloned().collect();
    assert_eq!(keys, fixture_set("agent_view_fields.txt"));
}

#[test]
fn runtime_ls_human_rendering_unchanged() {
    // Golden pin of the human `ls` header and first row shape.
    let env = private_env();
    let listener = UnixListener::bind(env.socket_path()).unwrap();
    let server = serve_once(
        listener,
        |request| json!({"jsonrpc":"2.0","id":request["id"],"result":[agent_view_sample()]}),
    );
    let output = env.command().args(["ls"]).output().unwrap();
    server.join().unwrap().expect("ls never reached the socket");
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2, "ls output shape changed:\n{stdout}");
    assert_eq!(
        lines[0],
        "ID            AGENT         STATE         PRIORITY      OUTCOME       REASON"
    );
    assert_eq!(
        lines[1],
        "a3f2          codex         Done          Interactive   clean         —"
    );
}

fn start_private_daemon(env: &PrivateEnv) -> (std::process::Child, bool) {
    let mut child = env
        .command()
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let socket = env.socket_path();
    let mut started = false;
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            break;
        }
        if let Ok(mut stream) = UnixStream::connect(&socket) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
            if writeln!(
                stream,
                "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"doctor\",\"params\":{{}}}}"
            )
            .is_ok()
            {
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                if reader.read_line(&mut line).is_ok() && line.contains("\"result\"") {
                    started = true;
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    (child, started)
}

fn stop_private_daemon(child: &mut std::process::Child) {
    // SAFETY: SIGTERM to our own just-spawned child pid.
    unsafe {
        let _ = libc::kill(child.id() as i32, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            _ if Instant::now() >= deadline => {
                let _ = child.kill();
                break;
            }
            _ => thread::sleep(Duration::from_millis(25)),
        }
    }
    let _ = child.wait();
}

#[test]
fn backup_restore_v6_state_survives_upgrade() {
    // Backup/restore procedure, exercised end to end on the v6 fixture:
    // copy the DB + global config BEFORE the upgrade, lose the live
    // copies, restore the backups, then start the current daemon —
    // it must migrate the restored v6 state forward intact and serve.
    let env = private_env();
    let names = names_map();
    let db_dir = env.state.join(&names["state_dir_name"]);
    fs::create_dir_all(&db_dir).unwrap();
    fs::set_permissions(&db_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let db_path = db_dir.join(&names["agent_state_file"]);
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(V6_DDL).unwrap();
    }
    let config_dir = env.config.join("vivarium");
    fs::create_dir_all(&config_dir).unwrap();
    let config_path = config_dir.join("vivarium.toml");
    let config_text = "[gate.build]\ntokens = 2\n";
    fs::write(&config_path, config_text).unwrap();

    // 1. Back up DB + config.
    let backup_dir = env.cwd.join("backup");
    fs::create_dir_all(&backup_dir).unwrap();
    let backup_db = backup_dir.join("vivarium.sqlite3");
    let backup_config = backup_dir.join("vivarium.toml");
    fs::copy(&db_path, &backup_db).unwrap();
    fs::copy(&config_path, &backup_config).unwrap();

    // 2. Lose the live copies (bad upgrade / wiped state), then restore.
    fs::remove_file(&db_path).unwrap();
    fs::remove_file(&config_path).unwrap();
    fs::copy(&backup_db, &db_path).unwrap();
    fs::copy(&backup_config, &config_path).unwrap();

    // 3. Current daemon migrates the restored v6 state and serves.
    let (mut child, started) = start_private_daemon(&env);
    stop_private_daemon(&mut child);
    assert!(started, "daemon never answered on restored v6 state");

    // 4. Restored state migrated intact: exact version, rows unchanged,
    //    config bytes unchanged and still parseable as global config.
    let conn = Connection::open(&db_path).unwrap();
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 11, "restored v6 DB must migrate to exactly 11");
    let agent_record: String = conn
        .query_row(
            "SELECT record FROM agents WHERE id = 'old-agent'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        agent_record,
        r#"{"id":"old-agent","provider":"codex","repo":"/repo","state":"Done","priority":"interactive","estimate":100,"memory_max":200}"#
    );
    let event_json: String = conn
        .query_row("SELECT json FROM events", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        event_json,
        r#"{"ts":"2026-01-01T00:00:00Z","agent":"old-agent","type":"running"}"#
    );
    let peak: i64 = conn
        .query_row(
            "SELECT peak_bytes FROM history WHERE signature = 'existing'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(peak, 600);
    let restored_config = fs::read_to_string(&config_path).unwrap();
    assert_eq!(restored_config, config_text);
    Config::from_toml(Some(&restored_config), None).unwrap();
}
