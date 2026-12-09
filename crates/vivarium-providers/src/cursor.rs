//! The `cursor` adapter (Cursor CLI, `cursor-agent`; primary name
//! `agent`): plain launch, L2 unverified, stat-only detection.
//!
//! v0.1 has no Cursor branch at all, so for a user-defined agent whose
//! `cmd` is this CLI the v0.1 behaviour is the generic one:
//! `argv = [cmd]`, daemon environment inherited (`integration.rs:153`).
//! This adapter reproduces that shape and invents no headless form: the
//! documented `-p` + `json|stream-json` shape
//! (research/providers-b §3.4-3.5) and the `agent acp` surface (§3.9)
//! are later, verified L2 steps (P-3/D85) — PROVIDER_COMPATIBILITY §4
//! says L1 only until measured live, and the research could not pin any
//! flag by live `--help` (§3 intro, §6.1). In particular `--force` is
//! never injected: its edit semantics conflict across the docs (§3.4).
//!
//! Upstream-documented-but-unverified L2 surface (all stay `unverified`):
//! headless `-p` (DOCS-indexed, §3.4), `json|stream-json` structured
//! output (§3.5), `session_id` in stream events (§3.6),
//! `--resume [chatId]`/`--continue` (§3.7; bare headless resume
//! UNCONFIRMED), stream terminal `result` turn signal (§3.5),
//! ACP `session/request_permission` waiting signal (§3.9), ACP
//! `session/cancel` protocol cancel (§3.9, optional), changelog-indexed
//! hooks (§3.9), and signal handling (§3.8, SIGTERM semantics
//! UNCONFIRMED). The plain launch uses none of these, so `session()`
//! reports no source and `translate()` is `None`.
//!
//! Detection is **stat-only** for this adapter, deliberately unlike the
//! bounded `--version` probe the others use: on this host, running
//! `cursor-agent --version`/`--help` created `~/.cursor/cli-config.json`
//! (INSTALL.md §16) — the probe has a home-directory write side effect,
//! so `detect()` only locates the executable and reports
//! `version = None`. [`parse_cursor_version`] documents the observed
//! banner grammar (`2026.12.04-3564be9`, INSTALL.md §13) for the future
//! bounded probe, but nothing here runs the binary to obtain it.

use crate::probe;
use crate::{
    CapabilitySet, DetectEnv, Detection, EventSource, LaunchPlan, LaunchRequest, ProviderAdapter,
    ProviderError, ProviderEvent, SessionIdSource, SessionSupport, StopPlan, StopStep,
};

/// Grace before escalation, matching the daemon's `TERM_GRACE`
/// (`vivarium-daemon/src/engine.rs:45`), as in the codex/opencode adapters.
const STOP_GRACE_MS: u64 = 2_000;

/// Parse a Cursor `--version` banner: a date-stamped build id such as
/// `2026.12.04-3564be9` (INSTALL.md §13). The dotted date must be three
/// numeric parts and the `-<build>` suffix non-empty alphanumeric; the
/// full token (including build id) is returned. Not used by `detect()`
/// — see the module docs on stat-only detection.
pub fn parse_cursor_version(text: &str) -> Option<String> {
    text.split_whitespace().find_map(|token| {
        let token =
            token.trim_matches(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '.' || ch == '-'));
        let (date, build) = token.split_once('-')?;
        let date_ok = date.split('.').count() == 3
            && date
                .split('.')
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
        let build_ok = !build.is_empty() && build.bytes().all(|b| b.is_ascii_alphanumeric());
        (date_ok && build_ok).then(|| token.to_owned())
    })
}

/// Cursor CLI adapter (plain launch shape, stat-only detection).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CursorAdapter;

impl CursorAdapter {
    /// Stable adapter id.
    pub const ID: &'static str = "cursor";

    pub fn new() -> Self {
        Self
    }
}

impl ProviderAdapter for CursorAdapter {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn detect(&self, env: &DetectEnv) -> Detection {
        // Stat-only by design (module docs): locate without executing —
        // a `--version` probe would write ~/.cursor/cli-config.json.
        // Version is therefore always None here; capabilities() does not
        // depend on a parsed version.
        match probe::locate(env) {
            Some(exe) => Detection {
                executable: Some(exe),
                version: None,
            },
            None => Detection {
                executable: None,
                version: None,
            },
        }
    }

    fn capabilities(&self, detection: &Detection) -> CapabilitySet {
        // L1 works for the plain launch. Every L2 item is documented
        // upstream (module docs, DOCS-indexed evidence only) but not
        // live-pinned, so all stay `unverified` (P-3, D73, D85;
        // PROVIDER_COMPATIBILITY §4: L1 only until measured).
        probe::l1_supported_l2_unverified(detection.found())
    }

    fn build(&self, request: &LaunchRequest) -> Result<LaunchPlan, ProviderError> {
        if request.program.trim().is_empty() {
            return Err(ProviderError::InvalidRequest("empty program".to_string()));
        }
        // v0.1 generic equivalence: argv[0] is the whole `cmd` string,
        // never split (callers pin the absolute `cursor-agent` path —
        // the bare `agent` name collides on PATH, providers-b §3.2);
        // no injected flags, in particular no `--force`/`--yolo`.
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
        // The plain launch captures no Cursor session id. Upstream puts
        // `session_id` on every stream event from `init` onward
        // (research/providers-b §3.6); harvesting it is a later L2 step.
        SessionSupport {
            source: SessionIdSource::Unavailable,
            can_resume: false,
        }
    }

    fn translate(&self, _source: EventSource, _line: &[u8]) -> Option<ProviderEvent> {
        // No v0.1 Cursor event channel exists; the documented NDJSON
        // events (§3.5) belong to the unverified headless shape.
        None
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
            "vv-providers-cursor-{tag}-{}-{nanos}",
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
        let adapter = CursorAdapter::new();
        assert_eq!(adapter.id(), "cursor");
        let plan = adapter.build(&request("cursor-agent")).unwrap();
        assert_eq!(plan.argv, vec!["cursor-agent"]);
        assert_eq!(plan.cwd, PathBuf::from("/tmp/work"));
        assert!(plan.env_allowlist.is_empty());
        let mut req = request("cursor-agent");
        req.args = vec!["--flag".into()];
        assert_eq!(
            adapter.build(&req).unwrap().argv,
            vec!["cursor-agent", "--flag"]
        );
        assert!(adapter.build(&request("")).is_err());
    }

    #[test]
    fn parse_cursor_version_handles_date_stamped_build() {
        for (text, want) in [
            ("2026.12.04-3564be9\n", Some("2026.12.04-3564be9")),
            ("0.29.7", None),
            ("garbage banner", None),
            ("", None),
            ("2026.12.04-", None),
        ] {
            assert_eq!(parse_cursor_version(text).as_deref(), want, "{text:?}");
        }
    }

    #[test]
    fn detect_is_stat_only_and_never_executes() {
        // The fake binary writes a marker if executed (mirroring the
        // real `--version` home-config side effect). Detect must find
        // it without running it, and report no version.
        let dir = tempdir("detect");
        let marker = dir.join("executed.marker");
        let body = format!(
            "#!/bin/sh\ntouch '{}'\necho '2026.12.04-3564be9'\n",
            marker.display()
        );
        let exe = script(&dir, "cursor-agent", &body);
        let adapter = CursorAdapter::new();
        let detection = adapter.detect(&DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "cursor-agent".into(),
        });
        assert_eq!(detection.executable, Some(exe));
        assert_eq!(detection.version, None);
        assert!(!marker.exists(), "detect must not execute the candidate");
        let missing = adapter.detect(&DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "no-such-cli".into(),
        });
        assert!(!missing.found());
        assert_eq!(missing.version, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn capabilities_claim_no_l2_without_verification() {
        let adapter = CursorAdapter::new();
        let found = Detection {
            executable: Some(PathBuf::from(
                "/home/user/.local/opt/vivarium-ai-cli/cursor-agent/cursor-agent",
            )),
            version: None,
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
        let adapter = CursorAdapter::new();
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
                adapter.translate(source, br#"{"type":"system","subtype":"init"}"#),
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
    /// suite). Unlike the other adapters this test is stat-only: it
    /// deliberately does NOT run `--version`, because that run writes
    /// `~/.cursor/cli-config.json` on this host (INSTALL.md §16). A
    /// `--version` pass would not count as compatibility anyway (D85).
    /// `cargo test -p vivarium-providers -- --ignored real_cursor`.
    #[test]
    #[ignore = "stat-only check of the installed cursor-agent; opt-in only"]
    fn real_cursor_detects_installed_cli_stat_only() {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let installed =
            home.map(|h| h.join(".local/opt/vivarium-ai-cli/cursor-agent/cursor-agent"));
        let (path_dirs, executable_name) = match installed {
            Some(path) if path.exists() => (Vec::new(), path.to_string_lossy().into_owned()),
            _ => (
                std::env::var_os("PATH")
                    .map(|p| std::env::split_paths(&p).collect())
                    .unwrap_or_default(),
                "cursor-agent".to_owned(),
            ),
        };
        let detection = CursorAdapter::new().detect(&DetectEnv {
            path_dirs,
            executable_name,
        });
        assert!(detection.found(), "cursor-agent not found");
        assert_eq!(detection.version, None, "stat-only: no --version probe");
    }
}
