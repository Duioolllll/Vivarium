//! Fixture-based parser tests against redacted real-CLI outputs
//! (task V02-P2-CLICOMPAT, stage A/B runs under memgate, 2026-12-10/11).
//!
//! Each fixture is one headless JSONL stream captured from the real CLI
//! with the prompt "Reply with the single word OK" in an empty temp
//! directory. Session/thread ids are redacted to `REDACTED_SESSION_ID`
//! and long strings truncated by the capture-side scrubber; structure
//! and event order are the real ones. These tests fail against the
//! v0.1 stub adapters (translate() == None, session Unavailable) and
//! pass once the adapters consume the verified headless shapes.

use std::path::PathBuf;

use vivarium_core::runtime_model::IoMode;
use vivarium_providers::{
    ClaudeAdapter, CodexAdapter, CopilotAdapter, Detection, EventSource, LaunchRequest,
    OpencodeAdapter, ProviderAdapter, ProviderEvent, RestartKind, ResumeRequest,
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

#[test]
fn session_sources_and_resume_argv_match_verified_forms() {
    // codex: exec resume --json --skip-git-repo-check <id> <prompt>
    let codex = CodexAdapter::new();
    let session = codex.session();
    assert_eq!(
        session.source,
        SessionIdSource::StructuredOutputField("thread_id".to_owned())
    );
    assert!(session.can_resume);
    let plan = codex.resume(&resume_request("/usr/bin/codex")).unwrap();
    assert_eq!(plan.kind, RestartKind::SessionResume);
    assert_eq!(
        plan.plan.argv,
        vec![
            "/usr/bin/codex",
            "exec",
            "resume",
            "--json",
            "--skip-git-repo-check",
            "test-session-1",
            PROMPT
        ]
    );

    // claude: -p --resume <id> --output-format stream-json --verbose
    // --permission-mode plan <prompt>
    let claude = ClaudeAdapter::new();
    let session = claude.session();
    assert_eq!(
        session.source,
        SessionIdSource::StructuredOutputField("session_id".to_owned())
    );
    assert!(session.can_resume);
    let program = "/home/kimdajungboom/.local/bin/claude";
    let plan = claude.resume(&resume_request(program)).unwrap();
    assert_eq!(plan.kind, RestartKind::SessionResume);
    assert_eq!(
        plan.plan.argv,
        vec![
            program,
            "-p",
            "--resume",
            "test-session-1",
            "--output-format",
            "stream-json",
            "--verbose",
            "--permission-mode",
            "plan",
            PROMPT
        ]
    );

    // copilot: -p --resume=<id> --output-format json --no-auto-update <prompt>
    let copilot = CopilotAdapter::new();
    let session = copilot.session();
    assert_eq!(
        session.source,
        SessionIdSource::StructuredOutputField("sessionId".to_owned())
    );
    assert!(session.can_resume);
    let program = "/home/kimdajungboom/.local/opt/vivarium-ai-cli/copilot/node_modules/.bin/copilot";
    let plan = copilot.resume(&resume_request(program)).unwrap();
    assert_eq!(plan.kind, RestartKind::SessionResume);
    assert_eq!(
        plan.plan.argv,
        vec![
            program,
            "-p",
            "--resume=test-session-1",
            "--output-format",
            "json",
            "--no-auto-update",
            PROMPT
        ]
    );

    // opencode: run --format json --standalone -s <id> <prompt>
    let opencode = OpencodeAdapter::new();
    let session = opencode.session();
    assert_eq!(
        session.source,
        SessionIdSource::StructuredOutputField("sessionID".to_owned())
    );
    assert!(session.can_resume);
    let program = "/home/kimdajungboom/.opencode/bin/opencode";
    let plan = opencode.resume(&resume_request(program)).unwrap();
    assert_eq!(plan.kind, RestartKind::SessionResume);
    assert_eq!(
        plan.plan.argv,
        vec![
            program,
            "run",
            "--format",
            "json",
            "--standalone",
            "-s",
            "test-session-1",
            PROMPT
        ]
    );
}

#[test]
fn resume_rejects_unsafe_session_ids() {
    let adapter = CodexAdapter::new();
    let mut request = resume_request("/usr/bin/codex");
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
