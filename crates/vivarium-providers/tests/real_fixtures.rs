//! Fixture-based parser tests against redacted real-CLI outputs
//! (task V02-P2-CLICOMPAT, stage A/B runs under memgate, 2026-12-10/11).
//!
//! Each fixture is one headless JSONL stream captured from the real CLI
//! with the prompt "Reply with the single word OK" in an empty temp
//! directory. Session/thread ids are redacted to `REDACTED_SESSION_ID`
//! and long strings truncated by the capture-side scrubber; structure
//! and event order are the real ones. The translate() assertions fail
//! against the v0.1 stub adapters (translate() == None) and pass once
//! the adapters consume the verified headless shapes.
//!
//! Resume is deliberately NOT enabled in the adapters (see CR7 at
//! `VERIFIED_RESUME_ARGV` below): the verified resume argv forms are
//! recorded there as data, and the tests assert the adapters still
//! report the default NotSupported resume.

use std::path::PathBuf;

use vivarium_core::runtime_model::IoMode;
use vivarium_providers::{
    ClaudeAdapter, CodexAdapter, CopilotAdapter, Detection, EventSource, LaunchRequest,
    OpencodeAdapter, ProviderAdapter, ProviderEvent, ResumeRequest, ResumeUnsupported,
    SessionIdSource,
};

const PROMPT: &str = "Reply with the single word OK";
const REDACTED: &str = "REDACTED_SESSION_ID";

fn mapped(adapter: &dyn ProviderAdapter, fixture: &str) -> Vec<ProviderEvent> {
    fixture
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| adapter.translate(EventSource::Stdout, line.as_bytes()))
        .collect()
}

fn event(kind: &str, session_id: Option<&str>) -> ProviderEvent {
    ProviderEvent {
        kind: kind.to_owned(),
        session_id: session_id.map(str::to_owned),
    }
}

#[test]
fn codex_fixture_maps_headless_events() {
    // codex exec --json: thread.started{thread_id}, turn.started,
    // item.completed, turn.completed{usage}.
    let fixture = include_str!("fixtures/real/codex/exec-json.jsonl");
    let adapter = CodexAdapter::new();
    assert_eq!(
        mapped(&adapter, fixture),
        vec![
            event("session_started", Some(REDACTED)),
            event("turn_completed", None),
        ]
    );
}

#[test]
fn claude_fixture_maps_headless_events() {
    // claude -p --output-format stream-json: system/init, assistant,
    // rate_limit_event, result{success}.
    let fixture = include_str!("fixtures/real/claude/stream-json.jsonl");
    let adapter = ClaudeAdapter::new();
    assert_eq!(
        mapped(&adapter, fixture),
        vec![
            event("session_started", Some(REDACTED)),
            event("turn_completed", Some(REDACTED)),
        ]
    );
}

#[test]
fn copilot_fixture_maps_headless_events() {
    // copilot -p --output-format json: session.start{data.sessionId},
    // … assistant.message "OK" …, result{sessionId,exitCode:0}.
    let fixture = include_str!("fixtures/real/copilot/prompt-json.jsonl");
    let adapter = CopilotAdapter::new();
    assert_eq!(
        mapped(&adapter, fixture),
        vec![
            event("session_started", Some(REDACTED)),
            event("turn_completed", Some(REDACTED)),
        ]
    );
}

#[test]
fn opencode_fixture_maps_headless_events() {
    // opencode run --format json --standalone (no authenticated
    // provider): step_start{sessionID}, error{provider.free-limit}.
    let fixture = include_str!("fixtures/real/opencode/run-json-error.jsonl");
    let adapter = OpencodeAdapter::new();
    assert_eq!(
        mapped(&adapter, fixture),
        vec![
            event("session_started", Some(REDACTED)),
            event("error", Some(REDACTED)),
        ]
    );
}

fn resume_request(program: &str) -> ResumeRequest {
    ResumeRequest {
        launch: LaunchRequest {
            program: program.to_owned(),
            args: vec![PROMPT.to_owned()],
            cwd: PathBuf::from("/tmp/work"),
            mode: IoMode::Stdio,
            session_id: None,
        },
        session_id: "test-session-1".to_owned(),
        detection: Detection {
            executable: Some(PathBuf::from(program)),
            version: None,
        },
    }
}

/// Verified headless resume argv forms (data only, recorded
/// 2026-12-10/11 against the real CLIs; session continuity matched
/// on resume for codex/claude/copilot, and to the provider error
/// for opencode).
///
/// CR7: enabling SessionResume for codex/claude/copilot/opencode
/// requires a daemon headless/W-4 mode decision. A terminal agent
/// must never be resumed with a headless argv: engine/work.rs W-4
/// `resume_outcome` would otherwise replace a v0.1 TERMINAL agent's
/// argv with one of these one-shot forms. Until that decision,
/// every adapter below must keep session() Unavailable and
/// resume() at the default NotSupported.
const VERIFIED_RESUME_ARGV: [(&str, &str); 4] = [
    (
        "codex",
        "codex exec resume --json --skip-git-repo-check <thread_id> <prompt>",
    ),
    (
        "claude",
        "claude -p --resume <session_id> --output-format stream-json --verbose --permission-mode plan <prompt>",
    ),
    (
        "copilot",
        "copilot -p --resume=<sessionId> --output-format json --no-auto-update <prompt>",
    ),
    (
        "opencode",
        "opencode run --format json --standalone -s <sessionID> <prompt>",
    ),
];

#[test]
fn adapters_keep_resume_not_supported_until_cr7() {
    // The verified argv forms above stay DATA (not code) until CR7.
    assert_eq!(VERIFIED_RESUME_ARGV.len(), 4);
    for (provider, argv) in VERIFIED_RESUME_ARGV {
        assert!(argv.starts_with(provider), "{argv}");
    }
    let adapters: [(&str, Box<dyn ProviderAdapter>, &str); 4] = [
        ("codex", Box::new(CodexAdapter::new()), "codex"),
        ("claude", Box::new(ClaudeAdapter::new()), "claude"),
        ("copilot", Box::new(CopilotAdapter::new()), "copilot"),
        ("opencode", Box::new(OpencodeAdapter::new()), "opencode"),
    ];
    for (name, adapter, program) in adapters {
        let session = adapter.session();
        assert_eq!(session.source, SessionIdSource::Unavailable, "{name}");
        assert!(!session.can_resume, "{name}");
        assert_eq!(
            adapter.resume(&resume_request(program)),
            Err(ResumeUnsupported::NotSupported(name.to_owned())),
            "{name}: resume must stay NotSupported until CR7"
        );
    }
}

#[test]
fn resume_rejects_unsafe_session_ids() {
    // Until CR7 the default resume() refuses every id; this pins that
    // flag-like/empty ids can never slip through if it is enabled.
    let adapter = CodexAdapter::new();
    let mut request = resume_request("codex");
    request.session_id = "-looks-like-a-flag".to_owned();
    assert!(
        adapter.resume(&request).is_err(),
        "flag-like session id must be refused"
    );
    request.session_id = String::new();
    assert!(
        adapter.resume(&request).is_err(),
        "empty session id must be refused"
    );
}
