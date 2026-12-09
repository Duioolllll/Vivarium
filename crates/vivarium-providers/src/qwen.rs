//! The `qwen` adapter (Qwen Code): plain launch, L2 unverified.
//!
//! v0.1 has no Qwen branch at all, so for a user-defined agent whose
//! `cmd` is this CLI the v0.1 behaviour is the generic one:
//! `argv = [cmd]`, daemon environment inherited (`integration.rs:153`).
//! This adapter reproduces that shape and invents no headless form: the
//! documented `-p` + `json|stream-json` shape
//! (research/providers-b §4.4-4.5) is a later, verified L2 step
//! (P-3/D85). In particular no approval flag is ever emitted here: the
//! research shows the legacy `--yolo/-y` hard-conflicts with
//! `--approval-mode`, so any future headless builder must emit exactly
//! one of them (§4.12) — the plain launch emits neither.
//!
//! Upstream-documented-but-unverified L2 surface (all stay `unverified`):
//! headless `-p` with stdin-append (§4.4), structured `json` (single
//! array) / `stream-json` NDJSON output (§4.5), `--session-id` +
//! `session_id` event identity (§4.6), `--continue`/`--resume <id> -p`
//! headless resume (§4.7), stream `result` events and the hook lifecycle
//! (`Stop`, …) turn signals (§4.5/§4.9), `PermissionRequest` /
//! `Notification(permission_prompt)` waiting signal plus the stream-json
//! `can_use_tool` control channel (§4.5/§4.9), protocol cancel
//! (PROVIDER_COMPATIBILITY §3 `?`; the control channel is documented in
//! source but its wire contract is UNCONFIRMED, §4.5), the hook system
//! (§4.9), and signal handling (§4.8, grace semantics UNCONFIRMED).
//! The plain launch uses none of these, so `session()` reports no source
//! and `translate()` is `None`. No opt-in plain-launch flag is documented
//! upstream with a verified spelling (the CLI has a managed-update
//! mechanism, INSTALL.md §18, but no verified disable flag), so none is
//! invented here.

use std::time::Duration;

use crate::probe::{self, DEFAULT_VERSION_TIMEOUT};
use crate::{
    CapabilitySet, DetectEnv, Detection, EventSource, LaunchPlan, LaunchRequest, ProviderAdapter,
    ProviderError, ProviderEvent, SessionIdSource, SessionSupport, StopPlan, StopStep,
};

/// Grace before escalation, matching the daemon's `TERM_GRACE`
/// (`vivarium-daemon/src/engine.rs:45`), as in the codex/opencode adapters.
const STOP_GRACE_MS: u64 = 2_000;

/// Qwen Code adapter (plain launch shape).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QwenAdapter {
    version_timeout: Duration,
}

impl Default for QwenAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl QwenAdapter {
    /// Stable adapter id.
    pub const ID: &'static str = "qwen";

    pub fn new() -> Self {
        Self {
            version_timeout: DEFAULT_VERSION_TIMEOUT,
        }
    }

    /// Override the `--version` probe budget (mainly for tests).
    pub fn with_version_timeout(mut self, timeout: Duration) -> Self {
        self.version_timeout = timeout;
        self
    }
}

impl ProviderAdapter for QwenAdapter {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn detect(&self, env: &DetectEnv) -> Detection {
        // Bounded `qwen --version` (prints a bare dotted version, e.g.
        // `0.29.7`, INSTALL.md §13; the CLI bootstrap fast-path answers
        // without loading the core, providers-b §4.2).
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
        // L1 works for the plain launch. Every L2 item is documented
        // upstream (module docs) but unverified here, so all stay
        // `unverified` (P-3, D73, D85).
        probe::l1_supported_l2_unverified(detection.found())
    }

    fn build(&self, request: &LaunchRequest) -> Result<LaunchPlan, ProviderError> {
        if request.program.trim().is_empty() {
            return Err(ProviderError::InvalidRequest("empty program".to_string()));
        }
        // v0.1 generic equivalence: argv[0] is the whole `cmd` string,
        // never split; no injected flags of any kind.
        let mut argv = vec![request.program.clone()];
        argv.extend(request.args.iter().cloned());
        Ok(LaunchPlan {
            argv,
            cwd: request.cwd.clone(),
            env_allowlist: Vec::new(),
            mode: request.mode,
        })
    }

    fn session(&self) -> SessionSupport {
        // The plain launch captures no Qwen session id. Upstream accepts
        // `--session-id` and echoes `session_id` in events
        // (research/providers-b §4.6); threading that is a later L2 step.
        SessionSupport {
            source: SessionIdSource::Unavailable,
            can_resume: false,
        }
    }

    fn translate(&self, _source: EventSource, _line: &[u8]) -> Option<ProviderEvent> {
        // No v0.1 Qwen event channel exists; the documented stream-json
        // events (§4.5) belong to the unverified headless shape.
        None
    }

    fn stop_plan(&self) -> StopPlan {
        // Same provider-independent platform order and grace as codex;
        // the built-in `--max-*` budgets (exit 55, §4.8) belong to the
        // future headless shape, not to this plan.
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
            "vv-providers-qwen-{tag}-{}-{nanos}",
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
        let adapter = QwenAdapter::new();
        assert_eq!(adapter.id(), "qwen");
        let plan = adapter.build(&request("qwen")).unwrap();
        assert_eq!(plan.argv, vec!["qwen"]);
        assert_eq!(plan.cwd, PathBuf::from("/tmp/work"));
        assert!(plan.env_allowlist.is_empty());
        let mut req = request("qwen");
        req.args = vec!["--flag".into()];
        assert_eq!(adapter.build(&req).unwrap().argv, vec!["qwen", "--flag"]);
        assert!(adapter.build(&request("")).is_err());
    }

    #[test]
    fn detect_finds_fake_qwen_and_parses_version() {
        let dir = tempdir("detect");
        let exe = script(&dir, "qwen", "#!/bin/sh\necho '0.29.7'\n");
        let adapter = QwenAdapter::new();
        let detection = adapter.detect(&DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "qwen".into(),
        });
        assert_eq!(detection.executable, Some(exe));
        assert_eq!(detection.version.as_deref(), Some("0.29.7"));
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
        let adapter = QwenAdapter::new().with_version_timeout(Duration::from_millis(100));
        script(&dir, "slow", "#!/bin/sh\nexec sleep 30\n");
        let started = std::time::Instant::now();
        let detection = adapter.detect(&DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "slow".into(),
        });
        assert!(detection.found());
        assert_eq!(detection.version, None);
        assert!(started.elapsed() < Duration::from_secs(5));

        script(&dir, "qwen", "#!/bin/sh\necho 'garbage banner'\n");
        let detection = QwenAdapter::new().detect(&DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "qwen".into(),
        });
        assert!(detection.found());
        assert_eq!(detection.version, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn capabilities_claim_no_l2_without_verification() {
        let adapter = QwenAdapter::new();
        let found = Detection {
            executable: Some(PathBuf::from(
                "/home/user/.local/opt/vivarium-ai-cli/qwen-code/node_modules/.bin/qwen",
            )),
            version: Some("0.29.7".into()),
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
        let adapter = QwenAdapter::new();
        let session = adapter.session();
        assert_eq!(session.source, SessionIdSource::Unavailable);
        assert!(!session.can_resume);
        assert_eq!(session.resume_argv("s1"), None);
        for source in [
            EventSource::Stdout,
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

    /// Manual check against the installed CLI (never in the default
    /// suite; a `--version` pass is not compatibility, D85):
    /// `cargo test -p vivarium-providers -- --ignored real_qwen`.
    #[test]
    #[ignore = "runs the installed qwen --version; opt-in only"]
    fn real_qwen_detects_installed_cli() {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let installed =
            home.map(|h| h.join(".local/opt/vivarium-ai-cli/qwen-code/node_modules/.bin/qwen"));
        let (path_dirs, executable_name) = match installed {
            Some(path) if path.exists() => (Vec::new(), path.to_string_lossy().into_owned()),
            _ => (
                std::env::var_os("PATH")
                    .map(|p| std::env::split_paths(&p).collect())
                    .unwrap_or_default(),
                "qwen".to_owned(),
            ),
        };
        let detection = QwenAdapter::new().detect(&DetectEnv {
            path_dirs,
            executable_name,
        });
        assert!(detection.found(), "qwen not found");
        assert!(detection.version.is_some(), "qwen --version unparsable");
    }
}
