//! The `codex` adapter: v0.1 behaviour reproduced exactly.
//!
//! v0.1 has precisely one provider branch in the launch path, and it is
//! Codex's: when the trusted agent config sets `hooks = "codex-notify"`,
//! the daemon appends `-c notify=[...]` to the argv and writes a
//! `codex-notify-<agent>.toml` file in the worktree (see `./behavior_inventory`
//! for the full list with file:line citations). This adapter reproduces
//! that argv, that file, and the CLI-side notify translation without
//! changing any of it. Everything upstream-documented but not exercised
//! by v0.1 (headless `exec --json`, app-server, `exec resume`, ...) stays
//! `unverified` (P-3); `build()` deliberately does not invent a headless
//! shape v0.1 never used.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;

use crate::probe::{self, DEFAULT_VERSION_TIMEOUT};
use crate::{
    CapabilitySet, DetectEnv, Detection, EventSource, LaunchPlan, LaunchRequest, ProviderAdapter,
    ProviderError, ProviderEvent, RestartKind, ResumePlan, ResumeRequest, ResumeUnsupported,
    SessionIdSource, SessionSupport, StopPlan, StopStep, validate_session_id,
};

/// Grace before escalation, matching the daemon's `TERM_GRACE`
/// (`vivarium-daemon/src/engine.rs:45`): SIGINT, wait 2 s, SIGTERM, then
/// cgroup kill. `StopPlan` carries one grace value, so the platform's
/// shorter intermediate settle is not representable here.
const STOP_GRACE_MS: u64 = 2_000;

/// The hook value v0.1 recognises (`hooks = "codex-notify"`).
pub const NOTIFY_HOOK: &str = "codex-notify";

/// The notify event type v0.1 forwards (`vivarium-cli/src/main.rs:263`).
pub const TURN_COMPLETE_KIND: &str = "agent-turn-complete";

/// Codex adapter. Construct with [`CodexAdapter::new`] for a plain launch
/// (no hook injection), or [`CodexAdapter::with_notify`] to reproduce the
/// v0.1 `hooks = "codex-notify"` behaviour.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexAdapter {
    /// `Some("codex-notify")` only in the `with_notify` shape.
    hooks: Option<String>,
    /// Path of the `vivarium` binary written into the notify argv.
    cli_path: Option<PathBuf>,
    /// Agent id written into the notify argv (`--agent <id>`).
    agent_id: Option<String>,
    version_timeout: Duration,
}

impl Default for CodexAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl CodexAdapter {
    /// Stable adapter id.
    pub const ID: &'static str = "codex";

    /// Plain adapter: no hook injection (`hooks` unset in config).
    pub fn new() -> Self {
        Self {
            hooks: None,
            cli_path: None,
            agent_id: None,
            version_timeout: DEFAULT_VERSION_TIMEOUT,
        }
    }

    /// Adapter reproducing `hooks = "codex-notify"`: `build()` appends the
    /// `-c notify=[...]` pair exactly as v0.1 `prepare_command` does, and
    /// [`Self::write_notify_file`] reproduces the file `codex_notify`
    /// writes. The daemon rewiring calls the file writer; `build()` itself
    /// stays pure (no filesystem access).
    pub fn with_notify(cli_path: impl Into<PathBuf>, agent_id: impl Into<String>) -> Self {
        Self {
            hooks: Some(NOTIFY_HOOK.to_owned()),
            cli_path: Some(cli_path.into()),
            agent_id: Some(agent_id.into()),
            version_timeout: DEFAULT_VERSION_TIMEOUT,
        }
    }

    /// Override the `--version` probe budget (mainly for tests).
    pub fn with_version_timeout(mut self, timeout: Duration) -> Self {
        self.version_timeout = timeout;
        self
    }

    /// The notify argv (`[<cli>, "event", "--agent", <id>, "codex-notify"]`)
    /// when this adapter carries the hook, else `None`.
    fn notify_argv(&self) -> Option<Vec<String>> {
        let (cli, agent) = match (&self.cli_path, &self.agent_id) {
            (Some(cli), Some(agent)) if self.hooks.as_deref() == Some(NOTIFY_HOOK) => (cli, agent),
            _ => return None,
        };
        let cli = cli.to_str()?.to_owned();
        Some(vec![
            cli,
            "event".to_owned(),
            "--agent".to_owned(),
            agent.clone(),
            NOTIFY_HOOK.to_owned(),
        ])
    }

    /// The TOML `-c` setting (`notify=[...]`) exactly as v0.1 formats it
    /// (`vivarium-daemon/src/integration.rs:305-306`, same `toml` crate).
    fn notify_setting(&self) -> Option<String> {
        let argv = self.notify_argv()?;
        let values: Vec<toml::Value> = argv.into_iter().map(toml::Value::String).collect();
        Some(format!("notify={}", toml::Value::Array(values)))
    }

    /// Reproduce `codex_notify` (`vivarium-daemon/src/integration.rs:270-307`):
    /// write `<worktree>/.vivarium/codex-notify-<agent>.toml` (mode 0600,
    /// via a `create_new` temp file renamed into place, stale temp removed,
    /// symlinked `.vivarium` rejected) and return the `-c` setting string.
    /// `build()` computes the same setting without touching the filesystem,
    /// so callers that only need the argv do not pay for the file.
    pub fn write_notify_file(&self, worktree: &Path) -> io::Result<String> {
        let invalid = |msg: &str| io::Error::new(io::ErrorKind::InvalidInput, msg.to_owned());
        let Some(argv) = self.notify_argv() else {
            return Err(invalid("codex adapter has no notify hook configured"));
        };
        let agent = self.agent_id.as_deref().expect("notify configured");
        let dir = worktree.join(".vivarium");
        fs::create_dir_all(&dir)?;
        if fs::symlink_metadata(&dir)?.is_symlink() {
            return Err(invalid("hook config path is a symlink"));
        }
        let path = dir.join(format!("codex-notify-{agent}.toml"));
        let temp = path.with_extension("tmp");
        match fs::remove_file(&temp) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        #[derive(Serialize)]
        struct Notify {
            notify: Vec<String>,
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        // toml::to_string on this struct cannot fail for plain strings; map
        // the (unreachable) error to InvalidInput rather than panicking.
        let text = toml::to_string(&Notify { notify: argv }).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("cannot serialize notify hook: {e}"),
            )
        })?;
        file.write_all(text.as_bytes())?;
        drop(file);
        fs::rename(&temp, &path)?;
        // Codex ignores notify in the project config layer; v0.1 applies the
        // saved value explicitly to each invocation via `-c` (integration.rs:303-306).
        self.notify_setting()
            .ok_or_else(|| invalid("codex adapter has no notify hook configured"))
    }
}

impl ProviderAdapter for CodexAdapter {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn detect(&self, env: &DetectEnv) -> Detection {
        // Bounded `codex --version` (research/providers-a §1.2: prints
        // `codex-cli <ver>`, exit 0, ~0.05-0.09 s on this host).
        match probe::locate(env) {
            Some(exe) => {
                let version = probe::probe_version(&exe, self.version_timeout);
                Detection {
                    executable: Some(exe),
                    version,
                }
            }
            None => Detection {
                executable: None,
                version: None,
            },
        }
    }

    fn capabilities(&self, detection: &Detection) -> CapabilitySet {
        // L1 works for the plain launch v0.1 performs. Every L2 item is
        // documented upstream (PROVIDER_COMPATIBILITY §3: `exec --json`,
        // thread_id, `exec resume`, app-server `turn/interrupt`, hooks)
        // but none is verified by an in-repo run yet, so all stay
        // `unverified` (P-3). Turn completion via notify is the one L2
        // behaviour v0.1 uses; the firing of real Codex notify is still
        // unverified here, so it is not claimed either.
        probe::l1_supported_l2_unverified(detection.found())
    }

    fn build(&self, request: &LaunchRequest) -> Result<LaunchPlan, ProviderError> {
        if request.program.trim().is_empty() {
            return Err(ProviderError::InvalidRequest("empty program".to_string()));
        }
        // v0.1 equivalence: the whole `cmd` string is argv[0], never split
        // (integration.rs `prepare_command`, tmux.rs `Command::new`), so an
        // executable path containing spaces keeps working.
        let mut argv = vec![request.program.clone()];
        // v0.1 position: the `-c` pair immediately follows argv[0]
        // (integration.rs:153-158). Caller-supplied args (a v0.2 addition;
        // v0.1 has none) follow it, so the v0.1 prefix is preserved.
        if let Some(setting) = self.notify_setting() {
            argv.push("-c".to_owned());
            argv.push(setting);
        }
        argv.extend(request.args.iter().cloned());
        Ok(LaunchPlan {
            argv,
            cwd: request.cwd.clone(),
            // v0.1 inherits the daemon environment wholesale (only PATH and
            // DBUS_SESSION_BUS_ADDRESS are adjusted by the pane launcher,
            // tmux.rs:417-425); the adapter declares no provider keys.
            env_allowlist: Vec::new(),
            mode: request.mode,
        })
    }

    fn session(&self) -> SessionSupport {
        // Verified 2026-12-10 (codex-cli 0.172.0, task V02-P2-CLICOMPAT):
        // `exec --json` emits `thread.started` carrying `thread_id`, and
        // `exec resume <thread_id> --json` continued that same thread.
        // The v0.1 notify path still captures no id (see translate()).
        SessionSupport {
            source: SessionIdSource::StructuredOutputField("thread_id".to_owned()),
            can_resume: true,
        }
    }

    fn resume(&self, request: &ResumeRequest) -> Result<ResumePlan, ResumeUnsupported> {
        validate_session_id(&request.session_id)?;
        if request.detection.executable.is_none() {
            return Err(ResumeUnsupported::ExecutableUnavailable(
                self.id().to_owned(),
            ));
        }
        let mut argv = vec![
            request.launch.program.clone(),
            "exec".to_owned(),
            "resume".to_owned(),
            "--json".to_owned(),
            "--skip-git-repo-check".to_owned(),
            request.session_id.clone(),
        ];
        argv.extend(request.launch.args.iter().cloned());
        Ok(ResumePlan {
            kind: RestartKind::SessionResume,
            plan: LaunchPlan {
                argv,
                cwd: request.launch.cwd.clone(),
                env_allowlist: Vec::new(),
                mode: request.launch.mode,
            },
        })
    }

    fn translate(&self, source: EventSource, line: &[u8]) -> Option<ProviderEvent> {
        // v0.1's notify hook channel (Hook source) is unchanged: mirror
        // main.rs:256-268 minus its error exits.
        if source == EventSource::Hook {
            let payload: serde_json::Value = serde_json::from_slice(line).ok()?;
            // `payload["type"]` on a non-object yields Null in v0.1; same here.
            let kind = payload.get("type")?.as_str()?;
            return (kind == TURN_COMPLETE_KIND).then(|| ProviderEvent {
                kind: TURN_COMPLETE_KIND.to_owned(),
                session_id: None,
            });
        }
        if source != EventSource::Stdout {
            return None;
        }
        // Verified headless shape (2026-12-10, codex-cli 0.172.0):
        // `exec --json` emits `thread.started{thread_id}`, `turn.started`,
        // `item.completed`, `turn.completed{usage}` on stdout (stderr is a
        // separate "Reading additional input from stdin..." notice).
        let payload: serde_json::Value = serde_json::from_slice(line).ok()?;
        match payload.get("type")?.as_str()? {
            "thread.started" => Some(ProviderEvent {
                kind: "session_started".to_owned(),
                session_id: Some(payload.get("thread_id")?.as_str()?.to_owned()),
            }),
            "turn.completed" => Some(ProviderEvent {
                kind: "turn_completed".to_owned(),
                session_id: None,
            }),
            _ => None,
        }
    }

    fn stop_plan(&self) -> StopPlan {
        // v0.1 platform order for every provider (platform.rs terminate_if):
        // SIGINT -> grace -> SIGTERM -> cgroup.kill. No protocol cancel is
        // attempted anywhere in v0.1 (app-server is never launched).
        StopPlan {
            steps: vec![StopStep::Sigint, StopStep::Sigterm, StopStep::CgroupKill],
            grace_ms: STOP_GRACE_MS,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Capability, CapabilityKey};
    use std::os::unix::fs::PermissionsExt;

    fn request(program: &str) -> LaunchRequest {
        LaunchRequest {
            program: program.to_owned(),
            args: Vec::new(),
            cwd: PathBuf::from("/tmp/work"),
            mode: vivarium_core::runtime_model::IoMode::Stdio,
            session_id: None,
        }
    }

    fn tempdir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "vv-providers-codex-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// The `-c` setting for cli=/opt/vivarium, agent=a1, as toml 0.8 renders
    /// `Value::Array` of strings (same crate+version the daemon formats
    /// with at integration.rs:306). Golden value, copied from that code.
    const NOTIFY_SETTING: &str =
        r#"notify=["/opt/vivarium", "event", "--agent", "a1", "codex-notify"]"#;

    #[test]
    fn build_without_hooks_is_plain_cmd_like_v01() {
        // Golden vs integration.rs:153 (argv = [cmd]) for the default
        // config shapes in core/config.rs tests (`cmd = "codex"`,
        // `cmd = "/usr/bin/codex"`).
        let adapter = CodexAdapter::new();
        assert_eq!(adapter.id(), "codex");
        let plan = adapter.build(&request("codex")).unwrap();
        assert_eq!(plan.argv, vec!["codex"]);
        assert_eq!(plan.cwd, PathBuf::from("/tmp/work"));
        assert!(plan.env_allowlist.is_empty());
        let plan = adapter.build(&request("/usr/bin/codex")).unwrap();
        assert_eq!(plan.argv, vec!["/usr/bin/codex"]);
        // Caller args (no v0.1 equivalent) append after the program.
        let mut req = request("codex");
        req.args = vec!["--flag".into()];
        assert_eq!(adapter.build(&req).unwrap().argv, vec!["codex", "--flag"]);
        let empty = request("  ");
        assert!(adapter.build(&empty).is_err());
    }

    #[test]
    fn build_with_notify_matches_v01_prepare_command() {
        // Golden vs integration.rs:153-158 + 287-306 (prepare_command with
        // hooks = "codex-notify", the core/config.rs default agent).
        let adapter = CodexAdapter::with_notify("/opt/vivarium", "a1");
        let plan = adapter.build(&request("codex")).unwrap();
        assert_eq!(plan.argv, vec!["codex", "-c", NOTIFY_SETTING]);
        // v0.1 prefix preserved when the caller adds args.
        let mut req = request("codex");
        req.args = vec!["extra".into()];
        assert_eq!(
            adapter.build(&req).unwrap().argv,
            vec!["codex", "-c", NOTIFY_SETTING, "extra"]
        );
        // Default Config codex agent (cmd + hooks) reproduces identically.
        let config = vivarium_core::config::Config::default();
        let agent = &config.agents["codex"];
        assert_eq!(agent.cmd, "codex");
        assert_eq!(agent.hooks.as_deref(), Some("codex-notify"));
        let adapter = CodexAdapter::with_notify("/opt/vivarium", "a1");
        assert_eq!(
            adapter.build(&request(&agent.cmd)).unwrap().argv,
            vec!["codex", "-c", NOTIFY_SETTING]
        );
    }

    #[test]
    fn write_notify_file_matches_v01_codex_notify() {
        // Golden vs integration.rs:270-307: path, mode 0600, contents, and
        // the returned setting string all match the v0.1 implementation.
        let dir = tempdir("notify");
        let adapter = CodexAdapter::with_notify("/opt/vivarium", "a1");
        let setting = adapter.write_notify_file(&dir).unwrap();
        assert_eq!(setting, NOTIFY_SETTING);
        let path = dir.join(".vivarium/codex-notify-a1.toml");
        let body = fs::read_to_string(&path).unwrap();
        assert_eq!(
            body,
            "notify = [\"/opt/vivarium\", \"event\", \"--agent\", \"a1\", \"codex-notify\"]\n"
        );
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        // Back-to-back launches rewrite via temp+rename without error.
        let _ = adapter.write_notify_file(&dir).unwrap();
        assert!(!dir.join(".vivarium/codex-notify-a1.tmp").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_notify_file_rejects_symlinked_vivarium_dir() {
        // integration.rs:277-279: a symlinked .vivarium dir is refused.
        let dir = tempdir("notify-symlink");
        let elsewhere = tempdir("notify-elsewhere");
        std::os::unix::fs::symlink(&elsewhere, dir.join(".vivarium")).unwrap();
        let adapter = CodexAdapter::with_notify("/opt/vivarium", "a1");
        assert!(adapter.write_notify_file(&dir).is_err());
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&elsewhere);
    }

    #[test]
    fn detect_finds_fake_codex_and_parses_version() {
        let dir = tempdir("detect");
        let exe = script(&dir, "codex", "#!/bin/sh\necho 'codex-cli 0.172.0'\n");
        let adapter = CodexAdapter::new();
        let env = DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "codex".into(),
        };
        let detection = adapter.detect(&env);
        assert_eq!(detection.executable, Some(exe));
        assert_eq!(detection.version.as_deref(), Some("0.172.0"));
        let missing = adapter.detect(&DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "no-such-cli".into(),
        });
        assert!(!missing.found());
        assert_eq!(missing.version, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_slow_binary_times_out_with_version_none() {
        let dir = tempdir("detect-slow");
        let exe = script(&dir, "codex", "#!/bin/sh\nexec sleep 30\n");
        let adapter = CodexAdapter::new().with_version_timeout(Duration::from_millis(100));
        let started = std::time::Instant::now();
        let detection = adapter.detect(&DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "codex".into(),
        });
        assert_eq!(detection.executable, Some(exe));
        assert_eq!(detection.version, None);
        assert!(started.elapsed() < Duration::from_secs(5));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_garbage_version_yields_none_but_found() {
        let dir = tempdir("detect-garbage");
        script(&dir, "codex", "#!/bin/sh\necho 'not a version'\n");
        let adapter = CodexAdapter::new();
        let detection = adapter.detect(&DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "codex".into(),
        });
        assert!(detection.found());
        assert_eq!(detection.version, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn capabilities_claim_no_l2_without_verification() {
        // P-3 / D73: no `supported` L2 claim without an in-repo verification
        // run. When found: L1 supported, every L2 unverified. Missing
        // binary: everything unavailable.
        let adapter = CodexAdapter::new();
        let found = Detection {
            executable: Some(PathBuf::from("/usr/bin/codex")),
            version: Some("0.172.0".into()),
        };
        let set = adapter.capabilities(&found);
        assert!(set.l1_fully_supported());
        for key in CapabilityKey::ALL {
            let want = if key.is_l2() {
                Capability::Unverified
            } else {
                Capability::Supported
            };
            assert_eq!(set.get(key), want, "{}", key.as_str());
        }
        let missing = Detection {
            executable: None,
            version: None,
        };
        let set = adapter.capabilities(&missing);
        for key in CapabilityKey::ALL {
            assert_eq!(set.get(key), Capability::Unavailable, "{}", key.as_str());
        }
    }

    #[test]
    fn translate_only_maps_hook_turn_complete_like_v01() {
        // Golden vs main.rs:256-268: hook payload {"type": ...} forwards
        // only "agent-turn-complete" (engine.rs hook() then maps it Idle).
        let adapter = CodexAdapter::with_notify("/opt/vivarium", "a1");
        let event = adapter
            .translate(
                EventSource::Hook,
                br#"{"type":"agent-turn-complete","thread-id":"t"}"#,
            )
            .unwrap();
        assert_eq!(event.kind, "agent-turn-complete");
        assert_eq!(event.session_id, None);
        for (source, line) in [
            (
                EventSource::Hook,
                br#"{"type":"something-else"}"#.as_slice(),
            ),
            (EventSource::Hook, br#"{}"#.as_slice()),
            (EventSource::Hook, b"not json".as_slice()),
            (EventSource::Hook, b"".as_slice()),
            (
                EventSource::Stdout,
                br#"{"type":"agent-turn-complete"}"#.as_slice(),
            ),
            (
                EventSource::Stderr,
                br#"{"type":"agent-turn-complete"}"#.as_slice(),
            ),
            (EventSource::PaneCapture, b"agent-turn-complete".as_slice()),
        ] {
            assert_eq!(adapter.translate(source, line), None, "{source:?} {line:?}");
        }
    }

    #[test]
    fn session_stop_plan_match_v01() {
        // No session id in v0.1; stop order = platform.rs terminate_if with
        // TERM_GRACE=2s (engine.rs:45) and no protocol cancel.
        let adapter = CodexAdapter::new();
        let session = adapter.session();
        assert_eq!(
            session.source,
            SessionIdSource::StructuredOutputField("thread_id".to_owned())
        );
        assert!(session.can_resume);
        assert_eq!(session.resume_argv("abc"), None);
        let stop = adapter.stop_plan();
        assert_eq!(
            stop.steps,
            vec![StopStep::Sigint, StopStep::Sigterm, StopStep::CgroupKill]
        );
        assert_eq!(stop.grace_ms, 2_000);
    }

    /// Manual check against the installed CLI (never in the default suite):
    /// `cargo test -p vivarium-providers -- --ignored real_codex`.
    #[test]
    #[ignore = "runs the installed codex --version; opt-in only"]
    fn real_codex_detects_installed_cli() {
        let path_dirs = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default();
        let detection = CodexAdapter::new().detect(&DetectEnv {
            path_dirs,
            executable_name: "codex".into(),
        });
        assert!(detection.found(), "codex not found on PATH");
        assert!(detection.version.is_some(), "codex --version unparsable");
    }
}
