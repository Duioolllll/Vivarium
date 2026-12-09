//! The `gemini` adapter (Google Gemini CLI): plain v0.1 launch, L2
//! unverified, Windows-interop binaries unavailable.
//!
//! v0.1 has no Gemini-specific launch branch: `gemini` is a name in the
//! init tool list (`vivarium-cli/src/init/detect.rs:14`) and launching it
//! is the plain generic path — `argv = [cmd]` (`integration.rs:153`).
//! This adapter reproduces that shape and invents no headless form: the
//! documented `-p` + `-o json|stream-json` shape (research/providers-a
//! §3.4-3.5) and the `--acp` JSON-RPC surface (§3.4) are L2 steps for
//! later, verified work (P-3/D85).
//!
//! Upstream-documented-but-unverified L2 surface (all stay `unverified`):
//! headless `-p` (§3.4), structured `json|stream-json` output (§3.5),
//! `init`-event/`--session-id` session identity (§3.6), `-r/--resume`
//! (§3.7; the `-p` combination was UNCONFIRMED in the research), stream
//! `result` events + `settings.json` hooks for turn signals (§3.5/§3.9),
//! ACP `session/request_permission` waiting signal (§3.9), ACP `cancel`
//! protocol cancel (§3.8), the hook system (§3.9), and SIGINT/SIGTERM →
//! AbortController signal handling (§3.8). The plain launch uses none of
//! these, so `session()` reports no source and `translate()` is `None`.
//!
//! Host facts that shape detection (PROVIDER_COMPATIBILITY §4): a
//! `/mnt/<drive>/…` executable is a Windows binary reached through WSL
//! interop, outside cgroup accounting, so `capabilities()` reports it
//! `unavailable` even though the file is found and executable (the
//! research observed exactly this shim, providers-a §3.1-3.2). A Linux
//! install now exists under `~/.local/opt/vivarium-ai-cli/gemini/`
//! (INSTALL.md §3, `@google/gemini-cli 0.73.0`); its `--version` is slow
//! (median 3.46 s, one 5.23 s run, INSTALL.md §4), so the default probe
//! budget here is 15 s instead of the shared 5 s — still hard-bounded.
//! `--raw-output` (disables output sanitisation, §3.12) is never injected.

use std::path::Path;
use std::time::Duration;

use crate::probe;
use crate::{
    CapabilitySet, DetectEnv, Detection, EventSource, LaunchPlan, LaunchRequest, ProviderAdapter,
    ProviderError, ProviderEvent, SessionIdSource, SessionSupport, StopPlan, StopStep,
};

/// Grace before escalation, matching the daemon's `TERM_GRACE`
/// (`vivarium-daemon/src/engine.rs:45`), as in the codex/opencode adapters.
const STOP_GRACE_MS: u64 = 2_000;

/// Default `--version` budget for this adapter: the installed Linux
/// Gemini answers in ~3.5 s median (5.23 s worst observed run,
/// INSTALL.md §4), well above the shared 5 s default's headroom, so the
/// budget is 15 s. It remains a hard deadline with kill-on-expiry.
const VERSION_TIMEOUT: Duration = Duration::from_secs(15);

/// True for a `/mnt/<drive>/…` path: a Windows binary under WSL interop,
/// not a Linux process Vivarium can cgroup-control
/// (PROVIDER_COMPATIBILITY §4, gemini row).
fn is_windows_interop_path(path: &Path) -> bool {
    path.starts_with("/mnt")
}

/// Gemini CLI adapter (plain launch shape).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeminiAdapter {
    version_timeout: Duration,
}

impl Default for GeminiAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl GeminiAdapter {
    /// Stable adapter id.
    pub const ID: &'static str = "gemini";

    pub fn new() -> Self {
        Self {
            version_timeout: VERSION_TIMEOUT,
        }
    }

    /// Override the `--version` probe budget (mainly for tests).
    pub fn with_version_timeout(mut self, timeout: Duration) -> Self {
        self.version_timeout = timeout;
        self
    }
}

impl ProviderAdapter for GeminiAdapter {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn detect(&self, env: &DetectEnv) -> Detection {
        // Bounded `gemini --version` (prints a bare dotted version, e.g.
        // `0.73.0`, INSTALL.md §4; the shared grammar extracts it).
        // Locating never executes the candidate; only the bounded
        // `--version` probe does. A Windows-interop executable is not
        // probed at all: executing it would run a Windows process
        // outside cgroup accounting, and capabilities() reports it
        // `unavailable` regardless of any version string.
        match probe::locate(env) {
            Some(exe) if is_windows_interop_path(&exe) => Detection {
                executable: Some(exe),
                version: None,
            },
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
        // A Windows-interop executable cannot be cgroup-controlled, so
        // it is `unavailable` for every key (PROVIDER_COMPATIBILITY §4).
        // Otherwise: L1 works for the plain launch; every L2 item is
        // documented upstream (module docs) but unverified here (P-3,
        // D73, D85), so all stay `unverified`.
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
        // v0.1 equivalence: argv[0] is the whole `cmd` string, never
        // split; no injected flags (no `-p` headless pinning, no
        // `--raw-output`).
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
        // The plain launch captures no Gemini session id. Upstream
        // carries one in the stream-json `init` event and accepts
        // `--session-id` (research/providers-a §3.6); extraction is a
        // later L2 step, not a v0.1 behaviour.
        SessionSupport {
            source: SessionIdSource::Unavailable,
            can_resume: false,
        }
    }

    fn translate(&self, _source: EventSource, _line: &[u8]) -> Option<ProviderEvent> {
        // v0.1 has no Gemini event channel; the documented stream-json
        // events (§3.5) belong to the unverified headless shape.
        None
    }

    fn stop_plan(&self) -> StopPlan {
        // Same provider-independent platform order and grace as codex;
        // the documented ACP `cancel` (§3.8) is never opened by the
        // plain launch.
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
            "vv-providers-gemini-{tag}-{}-{nanos}",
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
        let adapter = GeminiAdapter::new();
        assert_eq!(adapter.id(), "gemini");
        let plan = adapter.build(&request("gemini")).unwrap();
        assert_eq!(plan.argv, vec!["gemini"]);
        assert_eq!(plan.cwd, PathBuf::from("/tmp/work"));
        assert!(plan.env_allowlist.is_empty());
        let mut req = request("gemini");
        req.args = vec!["--flag".into()];
        assert_eq!(adapter.build(&req).unwrap().argv, vec!["gemini", "--flag"]);
        assert!(adapter.build(&request("")).is_err());
    }

    #[test]
    fn detect_finds_fake_gemini_and_parses_bare_version() {
        let dir = tempdir("detect");
        let exe = script(&dir, "gemini", "#!/bin/sh\necho '0.73.0'\n");
        let adapter = GeminiAdapter::new();
        let detection = adapter.detect(&DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "gemini".into(),
        });
        assert_eq!(detection.executable, Some(exe));
        assert_eq!(detection.version.as_deref(), Some("0.73.0"));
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
        let adapter = GeminiAdapter::new().with_version_timeout(Duration::from_millis(100));
        script(&dir, "slow", "#!/bin/sh\nexec sleep 30\n");
        let started = std::time::Instant::now();
        let detection = adapter.detect(&DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "slow".into(),
        });
        assert!(detection.found());
        assert_eq!(detection.version, None);
        assert!(started.elapsed() < Duration::from_secs(5));

        script(&dir, "gemini", "#!/bin/sh\necho 'garbage banner'\n");
        let detection = GeminiAdapter::new().detect(&DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "gemini".into(),
        });
        assert!(detection.found());
        assert_eq!(detection.version, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn capabilities_claim_no_l2_without_verification() {
        let adapter = GeminiAdapter::new();
        let linux = Detection {
            executable: Some(PathBuf::from(
                "/home/user/.local/opt/vivarium-ai-cli/gemini/node_modules/.bin/gemini",
            )),
            version: Some("0.73.0".into()),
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
        // Windows shim under /mnt/c: found on disk, but unavailable for
        // cgroup control (PROVIDER_COMPATIBILITY §4).
        let windows = Detection {
            executable: Some(PathBuf::from(
                "/mnt/c/Users/skqew/AppData/Roaming/npm/gemini",
            )),
            version: Some("0.45.2".into()),
        };
        let set = adapter.capabilities(&windows);
        assert!(!set.l1_fully_supported());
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
        let adapter = GeminiAdapter::new();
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
                adapter.translate(source, br#"{"type":"init","session_id":"s1"}"#),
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

    /// Manual check against the installed Linux CLI (never in the default
    /// suite; a `--version` pass is not compatibility, D85):
    /// `cargo test -p vivarium-providers -- --ignored real_gemini`.
    #[test]
    #[ignore = "runs the installed gemini --version; opt-in only"]
    fn real_gemini_detects_installed_cli() {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let installed =
            home.map(|h| h.join(".local/opt/vivarium-ai-cli/gemini/node_modules/.bin/gemini"));
        let (path_dirs, executable_name) = match installed {
            Some(path) if path.exists() => (Vec::new(), path.to_string_lossy().into_owned()),
            _ => (
                std::env::var_os("PATH")
                    .map(|p| std::env::split_paths(&p).collect())
                    .unwrap_or_default(),
                "gemini".to_owned(),
            ),
        };
        let detection = GeminiAdapter::new().detect(&DetectEnv {
            path_dirs,
            executable_name,
        });
        assert!(detection.found(), "linux gemini not found");
        assert!(detection.version.is_some(), "gemini --version unparsable");
    }
}
