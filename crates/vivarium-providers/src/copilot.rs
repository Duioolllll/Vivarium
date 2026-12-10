//! The `copilot` adapter (GitHub Copilot CLI, `@github/copilot`): plain
//! launch, L2 unverified, Windows-interop binaries unavailable.
//!
//! v0.1 has no Copilot branch at all (the retired `gh copilot` extension
//! is explicitly not targeted, research/providers-b §1.14), so for a
//! user-defined agent whose `cmd` is this CLI the v0.1 behaviour is the
//! generic one: `argv = [cmd]`, daemon environment inherited
//! (`integration.rs:153`). This adapter reproduces that shape and
//! invents no headless form: the documented `-p` +
//! `--output-format json` shape (§1.4-1.5) and the `--acp` surface
//! (§1.13) are later, verified L2 steps (P-3/D85).
//!
//! Upstream-documented-but-unverified L2 surface (all stay `unverified`):
//! headless `-p` (§1.4), JSONL structured output with the bundled
//! session-events schema (§1.5), `--session-id`/`--name` session identity
//! (§1.6), `--continue`/`--resume` (§1.7; exact headless flag placement
//! was UNCONFIRMED in the research), JSONL idle/result events (§1.5/§1.9),
//! `PermissionRequestedEvent` waiting signal (§1.9), protocol cancel via
//! the `--acp` surface whose cancel semantics are UNCONFIRMED (§1.8/§1.13,
//! PROVIDER_COMPATIBILITY §3 `?`), declarative hooks (§1.9), and signal
//! handling (§1.8, UNCONFIRMED). The plain launch uses none of these, so
//! `session()` reports no source and `translate()` is `None`.
//!
//! Two host shapes matter (PROVIDER_COMPATIBILITY §4): a
//! `/mnt/<drive>/…` executable is a Windows binary outside cgroup
//! accounting, so `capabilities()` reports it `unavailable` (the research
//! host had only the Windows shim, §1.1; a Linux install now exists
//! under `~/.local/opt/vivarium-ai-cli/copilot/`, INSTALL.md §3). And
//! `--version` prints a sentence-final period — `GitHub Copilot CLI
//! 1.0.123.` (INSTALL.md §4) — which the shared dotted grammar rejects,
//! so this adapter parses with [`parse_copilot_version`] through the
//! shared bounded probe.
//!
//! Safety opt-in (never default): `with_no_auto_update()` appends
//! `--no-auto-update` (flag verified in local `--help`, §1.10-1.12: the
//! CLI otherwise self-updates by default, mutating the pinned binary
//! under the wrapper). Headless approval flags (`--allow-all-tools` and
//! friends, §1.12) are not safety defaults for the plain launch and are
//! never injected here.

use std::path::Path;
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

/// Parse a Copilot `--version` banner: `GitHub Copilot CLI 1.0.123.`
/// (INSTALL.md §4; the trailing `.` is sentence punctuation, and an
/// update-hint line may follow). The first token that is an optional
/// `v` followed by a dotted numeric version wins.
pub fn parse_copilot_version(text: &str) -> Option<String> {
    text.split_whitespace().find_map(|token| {
        let token = token.trim_end_matches('.');
        let token = token
            .strip_prefix('v')
            .or_else(|| token.strip_prefix('V'))
            .unwrap_or(token);
        let valid = !token.is_empty()
            && token.contains('.')
            && !token.starts_with('.')
            && !token.ends_with('.')
            && token
                .split('.')
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
        valid.then(|| token.to_owned())
    })
}

/// True for a `/mnt/<drive>/…` path: a Windows binary under WSL interop,
/// not a Linux process Vivarium can cgroup-control
/// (PROVIDER_COMPATIBILITY §4, copilot row).
fn is_windows_interop_path(path: &Path) -> bool {
    path.starts_with("/mnt")
}

/// GitHub Copilot CLI adapter (plain launch shape).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopilotAdapter {
    version_timeout: Duration,
    no_auto_update: bool,
}

impl Default for CopilotAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl CopilotAdapter {
    /// Stable adapter id.
    pub const ID: &'static str = "copilot";

    pub fn new() -> Self {
        Self {
            version_timeout: DEFAULT_VERSION_TIMEOUT,
            no_auto_update: false,
        }
    }

    /// Override the `--version` probe budget (mainly for tests).
    pub fn with_version_timeout(mut self, timeout: Duration) -> Self {
        self.version_timeout = timeout;
        self
    }

    /// Opt in to appending `--no-auto-update`. Off by default: the plain
    /// launch stays byte-identical to the v0.1 generic shape.
    pub fn with_no_auto_update(mut self) -> Self {
        self.no_auto_update = true;
        self
    }
}

impl ProviderAdapter for CopilotAdapter {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn detect(&self, env: &DetectEnv) -> Detection {
        // Bounded `copilot --version` with the Copilot banner grammar:
        // the shared parser rejects `1.0.123.` (trailing period), this
        // one accepts it. Bounding (deadline, cap) is the shared probe's.
        // A Windows-interop executable is not probed at all (it would
        // run outside cgroup accounting); capabilities() reports it
        // `unavailable` regardless of any version string.
        match probe::locate(env) {
            Some(exe) if is_windows_interop_path(&exe) => Detection {
                executable: Some(exe),
                version: None,
            },
            Some(exe) => {
                let version =
                    probe::probe_version_with(&exe, self.version_timeout, parse_copilot_version);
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
        // Windows-interop executable: `unavailable` for every key
        // (PROVIDER_COMPATIBILITY §4). Otherwise L1 supported and every
        // L2 item documented-but-unverified (P-3, D73, D85).
        let windows = detection
            .executable
            .as_deref()
            .is_some_and(is_windows_interop_path);
        probe::l1_supported_l2_unverified(detection.found() && !windows)
    }

    fn build(&self, request: &LaunchRequest) -> Result<LaunchPlan, ProviderError> {
        if request.program.trim().is_empty() {
            return Err(ProviderError::InvalidRequest("empty program".to_string()));
        }
        // v0.1 generic equivalence: argv[0] is the whole `cmd` string,
        // never split; only the explicit opt-in flag may follow it.
        let mut argv = vec![request.program.clone()];
        if self.no_auto_update {
            argv.push("--no-auto-update".to_owned());
        }
        argv.extend(request.args.iter().cloned());
        Ok(LaunchPlan {
            argv,
            cwd: request.cwd.clone(),
            env_allowlist: Vec::new(),
            mode: request.mode,
        })
    }

    fn session(&self) -> SessionSupport {
        // Verified 2026-12-10 (Linux copilot, task V02-P2-CLICOMPAT):
        // `session.start` carries `data.sessionId` and the terminal
        // `result` carries top-level `sessionId`; `--resume=<id>`
        // continued that same session (result sessionId matched).
        // The `session.resume` event itself carries no session id.
        SessionSupport {
            source: SessionIdSource::StructuredOutputField("sessionId".to_owned()),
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
            {
                let mut flag = "--resume=".to_owned();
                flag.push_str(&request.session_id);
                flag
            },
            "--output-format".to_owned(),
            "json".to_owned(),
            "--no-auto-update".to_owned(),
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
        // Verified headless shape (2026-12-10, Linux copilot):
        // `-p --output-format json` emits JSONL session events on
        // stdout (stderr empty), incl. session.start and a terminal
        // result{sessionId,exitCode:0,usage}.
        let payload: serde_json::Value = serde_json::from_slice(line).ok()?;
        match payload.get("type")?.as_str()? {
            "session.start" => Some(ProviderEvent {
                kind: "session_started".to_owned(),
                session_id: payload
                    .get("data")
                    .and_then(|data| data.get("sessionId"))
                    .and_then(|v| v.as_str())
                    .map(str::to_owned),
            }),
            "result" => Some(ProviderEvent {
                kind: "turn_completed".to_owned(),
                session_id: payload
                    .get("sessionId")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned),
            }),
            _ => None,
        }
    }

    fn stop_plan(&self) -> StopPlan {
        // Same provider-independent platform order and grace as codex;
        // no protocol channel is opened by the plain launch.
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
    use std::path::PathBuf;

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
            "vv-providers-copilot-{tag}-{}-{nanos}",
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
        let adapter = CopilotAdapter::new();
        assert_eq!(adapter.id(), "copilot");
        let plan = adapter.build(&request("copilot")).unwrap();
        assert_eq!(plan.argv, vec!["copilot"]);
        assert_eq!(plan.cwd, PathBuf::from("/tmp/work"));
        assert!(plan.env_allowlist.is_empty());
        let mut req = request("copilot");
        req.args = vec!["--flag".into()];
        assert_eq!(adapter.build(&req).unwrap().argv, vec!["copilot", "--flag"]);
        assert!(adapter.build(&request("")).is_err());
    }

    #[test]
    fn build_no_auto_update_opt_in_appends_flag() {
        let adapter = CopilotAdapter::new().with_no_auto_update();
        let plan = adapter.build(&request("copilot")).unwrap();
        assert_eq!(plan.argv, vec!["copilot", "--no-auto-update"]);
        // Caller args follow the opt-in flag.
        let mut req = request("copilot");
        req.args = vec!["extra".into()];
        assert_eq!(
            adapter.build(&req).unwrap().argv,
            vec!["copilot", "--no-auto-update", "extra"]
        );
    }

    #[test]
    fn parse_copilot_version_handles_sentence_period() {
        for (text, want) in [
            ("GitHub Copilot CLI 1.0.123.\n", Some("1.0.123")),
            (
                "GitHub Copilot CLI 1.0.61.\nRun 'copilot update' to check for updates.\n",
                Some("1.0.61"),
            ),
            ("1.0.123", Some("1.0.123")),
            ("garbage banner", None),
            ("", None),
        ] {
            assert_eq!(parse_copilot_version(text).as_deref(), want, "{text:?}");
        }
    }

    #[test]
    fn detect_finds_fake_copilot_and_parses_version() {
        let dir = tempdir("detect");
        let exe = script(
            &dir,
            "copilot",
            "#!/bin/sh\necho 'GitHub Copilot CLI 1.0.61.'\n",
        );
        let adapter = CopilotAdapter::new();
        let detection = adapter.detect(&DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "copilot".into(),
        });
        assert_eq!(detection.executable, Some(exe));
        assert_eq!(detection.version.as_deref(), Some("1.0.61"));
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
        let adapter = CopilotAdapter::new().with_version_timeout(Duration::from_millis(100));
        script(&dir, "slow", "#!/bin/sh\nexec sleep 30\n");
        let started = std::time::Instant::now();
        let detection = adapter.detect(&DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "slow".into(),
        });
        assert!(detection.found());
        assert_eq!(detection.version, None);
        assert!(started.elapsed() < Duration::from_secs(5));

        script(&dir, "copilot", "#!/bin/sh\necho 'garbage banner'\n");
        let detection = CopilotAdapter::new().detect(&DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "copilot".into(),
        });
        assert!(detection.found());
        assert_eq!(detection.version, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn capabilities_claim_no_l2_without_verification() {
        let adapter = CopilotAdapter::new();
        let linux = Detection {
            executable: Some(PathBuf::from(
                "/home/user/.local/opt/vivarium-ai-cli/copilot/node_modules/.bin/copilot",
            )),
            version: Some("1.0.123".into()),
        };
        let set = adapter.capabilities(&linux);
        assert!(set.l1_fully_supported());
        for key in CapabilityKey::ALL {
            let want = if key.is_l2() {
                Capability::Unverified
            } else {
                Capability::Supported
            };
            assert_eq!(set.get(key), want, "{}", key.as_str());
        }
        let windows = Detection {
            executable: Some(PathBuf::from(
                "/mnt/c/Users/skqew/AppData/Roaming/npm/copilot",
            )),
            version: Some("1.0.61".into()),
        };
        let set = adapter.capabilities(&windows);
        for key in CapabilityKey::ALL {
            assert_eq!(set.get(key), Capability::Unavailable, "{}", key.as_str());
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
        let adapter = CopilotAdapter::new();
        let session = adapter.session();
        assert_eq!(
            session.source,
            SessionIdSource::StructuredOutputField("sessionId".to_owned())
        );
        assert!(session.can_resume);
        assert_eq!(session.resume_argv("s1"), None);
        for source in [
            EventSource::Stdout,
            EventSource::Stderr,
            EventSource::PaneCapture,
            EventSource::Hook,
        ] {
            assert_eq!(adapter.translate(source, br#"{"type":"idle"}"#), None);
        }
        let stop = adapter.stop_plan();
        assert_eq!(
            stop.steps,
            vec![StopStep::Sigint, StopStep::Sigterm, StopStep::CgroupKill]
        );
        assert_eq!(stop.grace_ms, 2_000);
    }

    /// Manual check against the installed Linux CLI (never in the default
    /// suite; a `--version` pass is not compatibility, D85):
    /// `cargo test -p vivarium-providers -- --ignored real_copilot`.
    #[test]
    #[ignore = "runs the installed copilot --version; opt-in only"]
    fn real_copilot_detects_installed_cli() {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let installed =
            home.map(|h| h.join(".local/opt/vivarium-ai-cli/copilot/node_modules/.bin/copilot"));
        let (path_dirs, executable_name) = match installed {
            Some(path) if path.exists() => (Vec::new(), path.to_string_lossy().into_owned()),
            _ => (
                std::env::var_os("PATH")
                    .map(|p| std::env::split_paths(&p).collect())
                    .unwrap_or_default(),
                "copilot".to_owned(),
            ),
        };
        let detection = CopilotAdapter::new().detect(&DetectEnv {
            path_dirs,
            executable_name,
        });
        assert!(detection.found(), "linux copilot not found");
        assert!(detection.version.is_some(), "copilot --version unparsable");
    }
}
