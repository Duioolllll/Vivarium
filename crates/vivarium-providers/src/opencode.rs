//! The `opencode` adapter: v0.1 behaviour reproduced exactly.
//!
//! v0.1 has no OpenCode-specific branch anywhere: `opencode` is only a
//! name in the init tool list (`vivarium-cli/src/init/detect.rs:15`), and
//! launching it is the plain generic path — `argv = [cmd]` with the daemon
//! environment inherited (`integration.rs:153`, `tmux.rs:417-425`). This
//! adapter therefore adds nothing to `build()` beyond the shared
//! shell-word split, and nothing would be gained by inventing the
//! documented `run --format json --standalone` headless shape here: that
//! is an L2 feature for a later, verified step (see the inventory module),
//! not a v0.1 behaviour. In particular `--standalone` is *not* injected,
//! because v0.1 never did (the shared-background-service escape described
//! in PROVIDER_COMPATIBILITY §4 belongs to that later headless work).

use std::time::Duration;

use crate::probe::{self, DEFAULT_VERSION_TIMEOUT};
use crate::{
    CapabilitySet, DetectEnv, Detection, EventSource, LaunchPlan, LaunchRequest, ProviderAdapter,
    ProviderError, ProviderEvent, RestartKind, ResumePlan, ResumeRequest, ResumeUnsupported,
    SessionIdSource, SessionSupport, StopPlan, StopStep, validate_session_id,
};

/// Grace before escalation, matching the daemon's `TERM_GRACE`
/// (`vivarium-daemon/src/engine.rs:45`), as in the codex adapter.
const STOP_GRACE_MS: u64 = 2_000;

/// OpenCode adapter (plain launch shape).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpencodeAdapter {
    version_timeout: Duration,
}

impl Default for OpencodeAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl OpencodeAdapter {
    /// Stable adapter id.
    pub const ID: &'static str = "opencode";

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

impl ProviderAdapter for OpencodeAdapter {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn detect(&self, env: &DetectEnv) -> Detection {
        // Bounded `opencode --version` (research/providers-a §4.2: prints
        // `opencode v<ver>`, exit 0, ~0.15 s on this host).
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
        // L1 works for the plain launch v0.1 performs. The L2 items are
        // documented upstream (PROVIDER_COMPATIBILITY §3: `run --format
        // json`, server-assigned session ids, `-s/-c` resume, API events,
        // SIGINT/SIGTERM session cancel) but none is verified by an in-repo
        // run yet, so all stay `unverified` (P-3, D73).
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
        // Identity with v0.1: no injected flags, no hook pair.
        argv.extend(request.args.iter().cloned());
        Ok(LaunchPlan {
            argv,
            cwd: request.cwd.clone(),
            // v0.1 inherits the daemon environment wholesale (only PATH and
            // DBUS_SESSION_BUS_ADDRESS are adjusted by the pane launcher).
            env_allowlist: Vec::new(),
            mode: request.mode,
        })
    }

    fn session(&self) -> SessionSupport {
        // Verified 2026-12-10 (opencode 2.3.2, task V02-P2-CLICOMPAT):
        // `run --format json --standalone` events carry top-level
        // `sessionID`, and `-s <id>` continued that same session (to
        // the expected provider.free-limit error: no authenticated
        // provider is connected on this host, so no turn completes).
        SessionSupport {
            source: SessionIdSource::StructuredOutputField("sessionID".to_owned()),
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
            "run".to_owned(),
            "--format".to_owned(),
            "json".to_owned(),
            "--standalone".to_owned(),
            "-s".to_owned(),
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
        if source != EventSource::Stdout {
            return None;
        }
        // Verified headless shape (2026-12-10, opencode 2.3.2):
        // `run --format json --standalone` emits step_start/error
        // JSONL on stdout (stderr empty), each with top-level
        // `sessionID`. step_finish stays unmapped: no successful
        // turn was observed on this host (free-limit 429).
        let payload: serde_json::Value = serde_json::from_slice(line).ok()?;
        let session_id = payload
            .get("sessionID")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        match payload.get("type")?.as_str()? {
            "step_start" => Some(ProviderEvent {
                kind: "session_started".to_owned(),
                session_id,
            }),
            "error" => Some(ProviderEvent {
                kind: "error".to_owned(),
                session_id,
            }),
            _ => None,
        }
    }

    fn stop_plan(&self) -> StopPlan {
        // Same provider-independent platform order and grace as codex.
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
            "vv-providers-opencode-{tag}-{}-{nanos}",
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
        // Golden vs integration.rs:153 for the config shape in
        // core/config.rs's `global_settings_are_retained...` test
        // (`[agents.opencode] cmd = "opencode"`, hooks None): v0.1 argv is
        // exactly ["opencode"] — notably no `--standalone`/`run` injection.
        let adapter = OpencodeAdapter::new();
        assert_eq!(adapter.id(), "opencode");
        let plan = adapter.build(&request("opencode")).unwrap();
        assert_eq!(plan.argv, vec!["opencode"]);
        assert_eq!(plan.cwd, PathBuf::from("/tmp/work"));
        assert!(plan.env_allowlist.is_empty());
        let mut req = request("opencode");
        req.args = vec!["--flag".into()];
        assert_eq!(
            adapter.build(&req).unwrap().argv,
            vec!["opencode", "--flag"]
        );
        assert!(adapter.build(&request("")).is_err());
    }

    #[test]
    fn detect_finds_fake_opencode_and_parses_version() {
        let dir = tempdir("detect");
        let exe = script(&dir, "opencode", "#!/bin/sh\necho 'opencode v2.3.2'\n");
        let adapter = OpencodeAdapter::new();
        let detection = adapter.detect(&DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "opencode".into(),
        });
        assert_eq!(detection.executable, Some(exe));
        assert_eq!(detection.version.as_deref(), Some("2.3.2"));
        let missing = adapter.detect(&DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "missing-cli".into(),
        });
        assert!(!missing.found());
        assert_eq!(missing.version, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_slow_and_garbage_binaries() {
        let dir = tempdir("detect-edge");
        let adapter = OpencodeAdapter::new().with_version_timeout(Duration::from_millis(100));
        script(&dir, "slow", "#!/bin/sh\nexec sleep 30\n");
        let started = std::time::Instant::now();
        let detection = adapter.detect(&DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "slow".into(),
        });
        assert!(detection.found());
        assert_eq!(detection.version, None);
        assert!(started.elapsed() < Duration::from_secs(5));

        script(&dir, "opencode", "#!/bin/sh\necho 'garbage banner'\n");
        let detection = OpencodeAdapter::new().detect(&DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "opencode".into(),
        });
        assert!(detection.found());
        assert_eq!(detection.version, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn capabilities_claim_no_l2_without_verification() {
        let adapter = OpencodeAdapter::new();
        let found = Detection {
            executable: Some(PathBuf::from("/home/user/.opencode/bin/opencode")),
            version: Some("2.3.2".into()),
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
    fn session_translate_stop_match_v01_nothing() {
        // v0.1 has no OpenCode session/event handling; stop is the shared
        // platform sequence with TERM_GRACE (engine.rs:45).
        let adapter = OpencodeAdapter::new();
        let session = adapter.session();
        assert_eq!(
            session.source,
            SessionIdSource::StructuredOutputField("sessionID".to_owned())
        );
        assert!(session.can_resume);
        assert_eq!(session.resume_argv("s1"), None);
        for source in [
            EventSource::Stdout,
            EventSource::Stderr,
            EventSource::PaneCapture,
            EventSource::Hook,
        ] {
            assert_eq!(
                adapter.translate(source, br#"{"type":"step_finish"}"#),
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

    /// Manual check against the installed CLI (never in the default suite):
    /// `cargo test -p vivarium-providers -- --ignored real_opencode`.
    #[test]
    #[ignore = "runs the installed opencode --version; opt-in only"]
    fn real_opencode_detects_installed_cli() {
        let path_dirs = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default();
        let detection = OpencodeAdapter::new().detect(&DetectEnv {
            path_dirs,
            executable_name: "opencode".into(),
        });
        assert!(detection.found(), "opencode not found on PATH");
        assert!(detection.version.is_some(), "opencode --version unparsable");
    }
}
