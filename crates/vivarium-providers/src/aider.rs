//! The `aider` adapter: plain launch, partial L2, several items
//! upstream-unsupported.
//!
//! v0.1 has no Aider branch at all, so for a user-defined agent whose
//! `cmd` is this CLI the v0.1 behaviour is the generic one:
//! `argv = [cmd]`, daemon environment inherited (`integration.rs:153`).
//! This adapter reproduces that shape and invents no headless form: the
//! documented `--message` one-shot (research/providers-b §2.4) is a
//! later L2 step, and even then only partial L2 is achievable (§2.13).
//!
//! Capability table (L2), per PROVIDER_COMPATIBILITY §3 and the research:
//! headless `--message` exists (§2.4) → `unverified`; interactive chat is
//! designed for a TTY, non-TTY behaviour UNCONFIRMED (§2.3) →
//! `pty_required` `unverified`; **structured output is upstream-absent**
//! — no `--output-format`, no JSON/JSONL mode in the full flag inventory
//! (§2.5) → `unsupported`; **no session id exists** upstream, state is
//! file-based (§2.6) → `session_id` `unsupported`; resume is only
//! `--restore-chat-history` Markdown replay, not session resume (§2.7) →
//! documented mechanism, so `unverified` (never `supported`); **no turn
//! event** exists (§2.5, PROVIDER_COMPATIBILITY §3 `U`) →
//! `turn_events` `unsupported`; waiting-for-input is observable only via
//! the `--notifications-command` on input wait (§2.9, not a structured
//! approval channel) → `waiting_input_signal` `unverified`;
//! **no in-band protocol cancel** (§2.8) → `protocol_cancel`
//! `unsupported`; **no hook subsystem** upstream (§2.9) → `hooks`
//! `unsupported`; Ctrl-C semantics are documented in source while
//! SIGTERM grace is UNCONFIRMED (§2.8) → `signal_handling` `unverified`.
//! None of the unverified items is exercised by the plain launch, so
//! `session()` reports no source and `translate()` is `None`.
//!
//! Safety opt-in (never default): Aider auto-commits by default —
//! `--auto-commits` and `--dirty-commits` both default True, so it can
//! commit pre-existing dirty changes into the user's repo (§2.12;
//! PROVIDER_COMPATIBILITY §4 requires the off flags for external
//! worktrees). `with_no_auto_commits()` appends `--no-auto-commits
//! --no-dirty-commits` (spellings verified in `aider/args.py`, §2.12).
//! Off by default so the plain launch stays identical to v0.1; the PM
//! decides wiring. Headless-only flags from the same pitfall list
//! (`--yes-always`, `--analytics-disable`, §2.12) belong to the future
//! `--message` shape and are not injected here.

use std::time::Duration;

use crate::probe::{self, DEFAULT_VERSION_TIMEOUT};
use crate::{
    Capability, CapabilityKey, CapabilitySet, DetectEnv, Detection, EventSource, LaunchPlan,
    LaunchRequest, ProviderAdapter, ProviderError, ProviderEvent, SessionIdSource, SessionSupport,
    StopPlan, StopStep,
};

/// Grace before escalation, matching the daemon's `TERM_GRACE`
/// (`vivarium-daemon/src/engine.rs:45`), as in the codex/opencode adapters.
const STOP_GRACE_MS: u64 = 2_000;

/// L2 items Aider does not have upstream (module docs cite the research
/// line for each). Everything else L2 stays `unverified`.
const UPSTREAM_UNSUPPORTED: [CapabilityKey; 5] = [
    CapabilityKey::StructuredOutput,
    CapabilityKey::SessionId,
    CapabilityKey::TurnEvents,
    CapabilityKey::ProtocolCancel,
    CapabilityKey::Hooks,
];

/// Aider adapter (plain launch shape).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiderAdapter {
    version_timeout: Duration,
    no_auto_commits: bool,
}

impl Default for AiderAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl AiderAdapter {
    /// Stable adapter id.
    pub const ID: &'static str = "aider";

    pub fn new() -> Self {
        Self {
            version_timeout: DEFAULT_VERSION_TIMEOUT,
            no_auto_commits: false,
        }
    }

    /// Override the `--version` probe budget (mainly for tests).
    pub fn with_version_timeout(mut self, timeout: Duration) -> Self {
        self.version_timeout = timeout;
        self
    }

    /// Opt in to `--no-auto-commits --no-dirty-commits` (the safety flags
    /// PROVIDER_COMPATIBILITY §4 requires for external worktrees). Off
    /// by default: the plain launch stays byte-identical to v0.1.
    pub fn with_no_auto_commits(mut self) -> Self {
        self.no_auto_commits = true;
        self
    }
}

impl ProviderAdapter for AiderAdapter {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn detect(&self, env: &DetectEnv) -> Detection {
        // Bounded `aider --version` (prints `aider 0.86.2`, INSTALL.md
        // §13; the shared dotted-version grammar extracts `0.86.2`).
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
        // L1 works for the plain launch. L2: upstream-absent items are
        // `unsupported` (table above); documented-but-unverified items
        // stay `unverified` (P-3, D73, D85). Nothing is `supported`.
        let mut set = probe::l1_supported_l2_unverified(detection.found());
        if detection.found() {
            for key in UPSTREAM_UNSUPPORTED {
                set.insert(key, Capability::Unsupported);
            }
        }
        set
    }

    fn build(&self, request: &LaunchRequest) -> Result<LaunchPlan, ProviderError> {
        if request.program.trim().is_empty() {
            return Err(ProviderError::InvalidRequest("empty program".to_string()));
        }
        // v0.1 generic equivalence: argv[0] is the whole `cmd` string,
        // never split; only the explicit auto-commit opt-in may follow.
        let mut argv = vec![request.program.clone()];
        if self.no_auto_commits {
            argv.push("--no-auto-commits".to_owned());
            argv.push("--no-dirty-commits".to_owned());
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
        // Aider has no session id upstream (§2.6) — there is nothing to
        // extract even in a future headless shape; Vivarium would have
        // to synthesise its own run↔history-file mapping (§2.13). The
        // `--restore-chat-history` replay (§2.7) is not session resume
        // and is not claimed here.
        SessionSupport {
            source: SessionIdSource::Unavailable,
            can_resume: false,
        }
    }

    fn translate(&self, _source: EventSource, _line: &[u8]) -> Option<ProviderEvent> {
        // No structured event stream exists upstream (§2.5); nothing to
        // translate in any mode.
        None
    }

    fn stop_plan(&self) -> StopPlan {
        // Same provider-independent platform order and grace as codex;
        // Aider documents no protocol cancel (§2.8).
        StopPlan {
            steps: vec![StopStep::Sigint, StopStep::Sigterm, StopStep::CgroupKill],
            grace_ms: STOP_GRACE_MS,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CapabilityKey as K;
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
            "vv-providers-aider-{tag}-{}-{nanos}",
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
        let adapter = AiderAdapter::new();
        assert_eq!(adapter.id(), "aider");
        let plan = adapter.build(&request("aider")).unwrap();
        assert_eq!(plan.argv, vec!["aider"]);
        assert_eq!(plan.cwd, PathBuf::from("/tmp/work"));
        assert!(plan.env_allowlist.is_empty());
        let mut req = request("aider");
        req.args = vec!["--flag".into()];
        assert_eq!(adapter.build(&req).unwrap().argv, vec!["aider", "--flag"]);
        assert!(adapter.build(&request("")).is_err());
    }

    #[test]
    fn build_no_auto_commits_opt_in_appends_safety_flags() {
        let adapter = AiderAdapter::new().with_no_auto_commits();
        let plan = adapter.build(&request("aider")).unwrap();
        assert_eq!(
            plan.argv,
            vec!["aider", "--no-auto-commits", "--no-dirty-commits"]
        );
        // Caller args follow the opt-in flags.
        let mut req = request("aider");
        req.args = vec!["extra".into()];
        assert_eq!(
            adapter.build(&req).unwrap().argv,
            vec!["aider", "--no-auto-commits", "--no-dirty-commits", "extra"]
        );
    }

    #[test]
    fn detect_finds_fake_aider_and_parses_version() {
        let dir = tempdir("detect");
        let exe = script(&dir, "aider", "#!/bin/sh\necho 'aider 0.86.2'\n");
        let adapter = AiderAdapter::new();
        let detection = adapter.detect(&DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "aider".into(),
        });
        assert_eq!(detection.executable, Some(exe));
        assert_eq!(detection.version.as_deref(), Some("0.86.2"));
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
        let adapter = AiderAdapter::new().with_version_timeout(Duration::from_millis(100));
        script(&dir, "slow", "#!/bin/sh\nexec sleep 30\n");
        let started = std::time::Instant::now();
        let detection = adapter.detect(&DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "slow".into(),
        });
        assert!(detection.found());
        assert_eq!(detection.version, None);
        assert!(started.elapsed() < Duration::from_secs(5));

        script(&dir, "aider", "#!/bin/sh\necho 'garbage banner'\n");
        let detection = AiderAdapter::new().detect(&DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "aider".into(),
        });
        assert!(detection.found());
        assert_eq!(detection.version, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn capabilities_mark_upstream_absent_items_unsupported() {
        // P-2/P-3: no L2 `supported` anywhere; the five items Aider does
        // not have upstream are `unsupported` (research/providers-b
        // §2.5/§2.6/§2.8/§2.9, PROVIDER_COMPATIBILITY §3 `U` rows).
        let adapter = AiderAdapter::new();
        let found = Detection {
            executable: Some(PathBuf::from(
                "/home/user/.local/opt/vivarium-ai-cli/aider/venv/bin/aider",
            )),
            version: Some("0.86.2".into()),
        };
        let set = adapter.capabilities(&found);
        assert!(set.l1_fully_supported());
        for key in CapabilityKey::ALL {
            let want = if !key.is_l2() {
                Capability::Supported
            } else if UPSTREAM_UNSUPPORTED.contains(&key) {
                Capability::Unsupported
            } else {
                Capability::Unverified
            };
            assert_eq!(set.get(key), want, "{}", key.as_str());
        }
        // Spot-check the documented-unsupported set explicitly.
        for key in [
            K::StructuredOutput,
            K::SessionId,
            K::TurnEvents,
            K::ProtocolCancel,
            K::Hooks,
        ] {
            assert_eq!(set.get(key), Capability::Unsupported, "{}", key.as_str());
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
        let adapter = AiderAdapter::new();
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
            assert_eq!(adapter.translate(source, b"{\"type\":\"result\"}"), None);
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
    /// `cargo test -p vivarium-providers -- --ignored real_aider`.
    #[test]
    #[ignore = "runs the installed aider --version; opt-in only"]
    fn real_aider_detects_installed_cli() {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let installed = home.map(|h| h.join(".local/opt/vivarium-ai-cli/aider/venv/bin/aider"));
        let (path_dirs, executable_name) = match installed {
            Some(path) if path.exists() => (Vec::new(), path.to_string_lossy().into_owned()),
            _ => (
                std::env::var_os("PATH")
                    .map(|p| std::env::split_paths(&p).collect())
                    .unwrap_or_default(),
                "aider".to_owned(),
            ),
        };
        let detection = AiderAdapter::new().detect(&DetectEnv {
            path_dirs,
            executable_name,
        });
        assert!(detection.found(), "aider not found");
        assert!(detection.version.is_some(), "aider --version unparsable");
    }
}
