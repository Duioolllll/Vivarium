//! The `claude` adapter (Claude Code): plain v0.1 launch, L2 unverified.
//!
//! v0.1 has no Claude-specific launch branch: `claude` is a name in the
//! init tool list (`vivarium-cli/src/init/detect.rs:12`) and launching it
//! is the plain generic path — `argv = [cmd]` with the daemon environment
//! inherited (`integration.rs:153`, `tmux.rs:417-425`). This adapter
//! reproduces exactly that shape and invents no headless form: the
//! documented `-p/--print` + `--output-format stream-json` shape
//! (research/providers-a §2.4-2.5) is an L2 step for later, verified work
//! (P-3/D85: `--version` success is not compatibility).
//!
//! Upstream-documented-but-unverified L2 surface (all stay `unverified`):
//! headless `-p` (§2.4), structured `json|stream-json` output (§2.5),
//! `session_id` in output / `--session-id` (§2.6), `-c/-r/--fork-session`
//! resume (§2.7), stream `result` + `Stop` hook turn signals (§2.5/§2.9),
//! `PermissionRequest` hook waiting signal (§2.9), stream-json `interrupt`
//! protocol cancel (§2.8), the `settings.json` hook system (§2.9), and
//! SIGTERM→143/SessionEnd + SIGINT graceful signal handling (§2.8).
//! None of these is used by the plain launch, so `session()` reports no
//! source and `translate()` recognises nothing — extraction of the
//! documented `session_id` field is a later L2 step, as with codex.
//!
//! Safety defaults the research marks required are never injected by
//! default. `--bare` (skips the workspace-trust dialog and hooks) and
//! `--bg` (background sessions escape direct supervision) are prohibited
//! by PROVIDER_COMPATIBILITY §4 and are simply never added here. The one
//! opt-in is the auto-updater: `with_disable_autoupdater()` adds the
//! `DISABLE_AUTOUPDATER` env *name* to the plan allowlist (research
//! providers-a §2.10/§2.12: the native install auto-updates in the
//! background, swapping the binary under a long-lived wrapper). The PM
//! decides wiring; the default plan is unchanged.

use std::time::Duration;

use crate::probe::{self, DEFAULT_VERSION_TIMEOUT};
use crate::{
    CapabilitySet, DetectEnv, Detection, EventSource, LaunchPlan, LaunchRequest, ProviderAdapter,
    ProviderError, ProviderEvent, RestartKind, ResumePlan, ResumeRequest, ResumeUnsupported,
    SessionIdSource, SessionSupport, StopPlan, StopStep, validate_session_id,
};

/// Grace before escalation, matching the daemon's `TERM_GRACE`
/// (`vivarium-daemon/src/engine.rs:45`), as in the codex/opencode adapters.
const STOP_GRACE_MS: u64 = 2_000;

/// Env var name the opt-in auto-updater disable declares (name only; the
/// daemon supplies the value, research/providers-a §2.10).
pub const DISABLE_AUTOUPDATER_ENV: &str = "DISABLE_AUTOUPDATER";

/// Claude Code adapter (plain launch shape).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeAdapter {
    version_timeout: Duration,
    disable_autoupdater: bool,
}

impl Default for ClaudeAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl ClaudeAdapter {
    /// Stable adapter id.
    pub const ID: &'static str = "claude";

    pub fn new() -> Self {
        Self {
            version_timeout: DEFAULT_VERSION_TIMEOUT,
            disable_autoupdater: false,
        }
    }

    /// Override the `--version` probe budget (mainly for tests).
    pub fn with_version_timeout(mut self, timeout: Duration) -> Self {
        self.version_timeout = timeout;
        self
    }

    /// Opt in to declaring `DISABLE_AUTOUPDATER` in the plan env
    /// allowlist. Off by default: `build()` then stays byte-identical to
    /// the v0.1 plain launch.
    pub fn with_disable_autoupdater(mut self) -> Self {
        self.disable_autoupdater = true;
        self
    }
}

impl ProviderAdapter for ClaudeAdapter {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn detect(&self, env: &DetectEnv) -> Detection {
        // Bounded `claude --version` (research/providers-a §2.2: prints
        // `2.1.339 (Claude Code)`, exit 0, ~0.01 s on this host; the
        // shared dotted-version grammar extracts `2.1.339`).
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
        // documented upstream (module docs above) but none is verified by
        // an in-repo run yet, so all stay `unverified` (P-3, D73, D85).
        probe::l1_supported_l2_unverified(detection.found())
    }

    fn build(&self, request: &LaunchRequest) -> Result<LaunchPlan, ProviderError> {
        if request.program.trim().is_empty() {
            return Err(ProviderError::InvalidRequest("empty program".to_string()));
        }
        // v0.1 equivalence: the whole `cmd` string is argv[0], never split
        // (integration.rs `prepare_command`, tmux.rs `Command::new`), so an
        // executable path containing spaces keeps working. No injected
        // flags: in particular no `--bare`/`--bg`/headless `-p` shape.
        let mut argv = vec![request.program.clone()];
        argv.extend(request.args.iter().cloned());
        Ok(LaunchPlan {
            argv,
            cwd: request.cwd.clone(),
            // v0.1 inherits the daemon environment wholesale; the adapter
            // declares no provider keys unless the auto-updater opt-in is
            // on (name only, value supplied by the daemon environment).
            env_allowlist: if self.disable_autoupdater {
                vec![DISABLE_AUTOUPDATER_ENV.to_owned()]
            } else {
                Vec::new()
            },
            mode: request.mode,
        })
    }

    fn session(&self) -> SessionSupport {
        // Verified 2026-12-10 (claude 2.1.339, task V02-P2-CLICOMPAT):
        // every stream-json event carries `session_id`, and
        // `-p --resume <id>` continued that same session.
        SessionSupport {
            source: SessionIdSource::StructuredOutputField("session_id".to_owned()),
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
            "-p".to_owned(),
            "--resume".to_owned(),
            request.session_id.clone(),
            "--output-format".to_owned(),
            "stream-json".to_owned(),
            "--verbose".to_owned(),
            "--permission-mode".to_owned(),
            "plan".to_owned(),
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
        if source != EventSource::Stdout {
            return None;
        }
        // Verified headless shape (2026-12-10, claude 2.1.339):
        // `-p --output-format stream-json --verbose` emits system/init,
        // assistant, rate_limit_event and a terminal result on stdout
        // (stderr empty), each carrying `session_id`.
        let payload: serde_json::Value = serde_json::from_slice(line).ok()?;
        let session_id = payload
            .get("session_id")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        match (
            payload.get("type")?.as_str()?,
            payload.get("subtype").and_then(|v| v.as_str()),
        ) {
            ("result", _) => Some(ProviderEvent {
                kind: "turn_completed".to_owned(),
                session_id,
            }),
            ("system", Some("init")) => Some(ProviderEvent {
                kind: "session_started".to_owned(),
                session_id,
            }),
            _ => None,
        }
    }

    fn stop_plan(&self) -> StopPlan {
        // Same provider-independent platform order and grace as codex;
        // the documented stream-json `interrupt` (§2.8) is never opened
        // by the plain launch, so no protocol-cancel step is planned.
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
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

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
            "vv-providers-claude-{tag}-{}-{nanos}",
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

    #[test]
    fn build_is_plain_cmd_like_v01() {
        // Golden vs integration.rs:153 for the init shape in
        // vivarium-cli/src/init/mod.rs:548 (`cmd = "claude"`): v0.1 argv
        // is exactly ["claude"] — no `-p`, `--bare` or `--bg` injection.
        let adapter = ClaudeAdapter::new();
        assert_eq!(adapter.id(), "claude");
        let plan = adapter.build(&request("claude")).unwrap();
        assert_eq!(plan.argv, vec!["claude"]);
        assert_eq!(plan.cwd, PathBuf::from("/tmp/work"));
        assert!(plan.env_allowlist.is_empty());
        let mut req = request("claude");
        req.args = vec!["--flag".into(), "a b".into()];
        assert_eq!(
            adapter.build(&req).unwrap().argv,
            vec!["claude", "--flag", "a b"]
        );
        assert!(adapter.build(&request("  ")).is_err());
    }

    #[test]
    fn build_disable_autoupdater_opt_in_declares_env_name_only() {
        // Default off (v0.1-identical, see above); opt-in adds only the
        // env name, never argv flags.
        let adapter = ClaudeAdapter::new().with_disable_autoupdater();
        let plan = adapter.build(&request("claude")).unwrap();
        assert_eq!(plan.argv, vec!["claude"]);
        assert_eq!(plan.env_allowlist, vec!["DISABLE_AUTOUPDATER"]);
    }

    #[test]
    fn detect_finds_fake_claude_and_parses_version() {
        let dir = tempdir("detect");
        let exe = script(&dir, "claude", "#!/bin/sh\necho '2.1.339 (Claude Code)'\n");
        let adapter = ClaudeAdapter::new();
        let detection = adapter.detect(&DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "claude".into(),
        });
        assert_eq!(detection.executable, Some(exe));
        assert_eq!(detection.version.as_deref(), Some("2.1.339"));
        let missing = adapter.detect(&DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "no-such-cli".into(),
        });
        assert!(!missing.found());
        assert_eq!(missing.version, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_slow_and_garbage_binaries() {
        let dir = tempdir("detect-edge");
        let adapter = ClaudeAdapter::new().with_version_timeout(Duration::from_millis(100));
        script(&dir, "slow", "#!/bin/sh\nexec sleep 30\n");
        let started = std::time::Instant::now();
        let detection = adapter.detect(&DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "slow".into(),
        });
        assert!(detection.found());
        assert_eq!(detection.version, None);
        assert!(started.elapsed() < Duration::from_secs(5));

        script(&dir, "claude", "#!/bin/sh\necho 'garbage banner'\n");
        let detection = ClaudeAdapter::new().detect(&DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "claude".into(),
        });
        assert!(detection.found());
        assert_eq!(detection.version, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn capabilities_claim_no_l2_without_verification() {
        let adapter = ClaudeAdapter::new();
        let found = Detection {
            executable: Some(PathBuf::from("/home/user/.local/bin/claude")),
            version: Some("2.1.339".into()),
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
        let set = adapter.capabilities(&Detection {
            executable: None,
            version: None,
        });
        for key in CapabilityKey::ALL {
            assert_eq!(set.get(key), Capability::Unavailable, "{}", key.as_str());
        }
    }

    #[test]
    fn session_translate_stop_match_v01_nothing() {
        let adapter = ClaudeAdapter::new();
        let session = adapter.session();
        assert_eq!(
            session.source,
            SessionIdSource::StructuredOutputField("session_id".to_owned())
        );
        assert!(session.can_resume);
        assert_eq!(session.resume_argv("s1"), None);
        // Verified headless shape: stdout result maps to turn_completed;
        // every other source stays unmapped.
        assert_eq!(
            adapter.translate(
                EventSource::Stdout,
                br#"{"type":"result","session_id":"s1"}"#
            ),
            Some(ProviderEvent {
                kind: "turn_completed".to_owned(),
                session_id: Some("s1".to_owned()),
            })
        );
        for source in [
            EventSource::Stderr,
            EventSource::PaneCapture,
            EventSource::Hook,
        ] {
            assert_eq!(
                adapter.translate(source, br#"{"type":"result","session_id":"s1"}"#),
                None
            );
        }
        let stop = adapter.stop_plan();
        assert_eq!(
            stop.steps,
            vec![StopStep::Sigint, StopStep::Sigterm, StopStep::CgroupKill]
        );
        assert_eq!(stop.grace_ms, 2_000);
    }

    /// Manual check against the installed CLI (never in the default suite;
    /// a `--version` pass is not compatibility, D85):
    /// `cargo test -p vivarium-providers -- --ignored real_claude`.
    #[test]
    #[ignore = "runs the installed claude --version; opt-in only"]
    fn real_claude_detects_installed_cli() {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let installed = home.map(|h| h.join(".local/bin/claude"));
        let (path_dirs, executable_name) = match installed {
            Some(path) if path.exists() => (Vec::new(), path.to_string_lossy().into_owned()),
            _ => (
                std::env::var_os("PATH")
                    .map(|p| std::env::split_paths(&p).collect())
                    .unwrap_or_default(),
                "claude".to_owned(),
            ),
        };
        let detection = ClaudeAdapter::new().detect(&DetectEnv {
            path_dirs,
            executable_name,
        });
        assert!(detection.found(), "claude not found");
        assert!(detection.version.is_some(), "claude --version unparsable");
    }
}
