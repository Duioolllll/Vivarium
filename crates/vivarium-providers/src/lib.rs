//! Provider adapters (ARCHITECTURE §5, D50): the only crate that may branch
//! on a provider name.
//!
//! Phase 1 ships the [`ProviderAdapter`] contract plus the `generic`,
//! `codex` and `opencode` adapters reproducing v0.1 launch behaviour
//! exactly; Phase 2 adds `claude`, `gemini`, `copilot`, `qwen`,
//! `cursor` and `aider` in the same plain-launch pattern (no injected
//! headless shape; every L2 claim stays `unverified` or, where upstream
//! lacks the feature, `unsupported`). Core,
//! daemon and sys never learn provider names — they call this trait. The
//! module [`behavior_inventory`] lists every provider-specific behaviour
//! in v0.1 with file:line citations, for the daemon rewiring that follows.
//!
//! Commands are argv arrays only (never shell strings, R-2). Capability
//! values are the four-valued set of §5: nothing is advertised as supported
//! before it is verified (`unverified`).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use vivarium_core::runtime_model::IoMode;

pub mod aider;
pub mod behavior_inventory;
pub mod claude;
pub mod codex;
pub mod copilot;
pub mod cursor;
pub mod gemini;
pub mod opencode;
pub(crate) mod probe;
pub mod qwen;
pub mod registry;

pub use aider::AiderAdapter;
pub use claude::ClaudeAdapter;
pub use codex::CodexAdapter;
pub use copilot::CopilotAdapter;
pub use cursor::CursorAdapter;
pub use gemini::GeminiAdapter;
pub use opencode::OpencodeAdapter;
pub use qwen::QwenAdapter;

/// Support level of one capability on this host/provider version (§5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    /// Implemented upstream and verified here.
    Supported,
    /// Not available upstream.
    Unsupported,
    /// Cannot be detected/measured on this host.
    Unavailable,
    /// Documented upstream but not yet verified here. The default for
    /// anything unclaimed: never advertise unverified support.
    Unverified,
}

impl Capability {
    /// Stable snake_case name.
    pub fn as_str(self) -> &'static str {
        match self {
            Capability::Supported => "supported",
            Capability::Unsupported => "unsupported",
            Capability::Unavailable => "unavailable",
            Capability::Unverified => "unverified",
        }
    }

    /// True only for [`Capability::Supported`].
    pub fn is_supported(self) -> bool {
        matches!(self, Capability::Supported)
    }
}

/// Which compatibility level a capability key belongs to
/// (PROVIDER_COMPATIBILITY §1): L1 generic runtime, L2 provider integration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityLevel {
    /// L1: launch, tracking, isolation, admission, monitoring, stop, gate —
    /// needs only an executable.
    L1,
    /// L2: provider-specific headless/session/event features.
    L2,
}

/// One capability item key. L1 keys are the generic-runtime list of
/// PROVIDER_COMPATIBILITY §1; L2 keys are the ARCHITECTURE §5 item list
/// plus the signal-handling row of PROVIDER_COMPATIBILITY §3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityKey {
    // L1 (generic runtime).
    /// Process launch (executable, argv, cwd, env).
    Launch,
    /// Process-tree tracking inside the workload cgroup.
    ProcessTree,
    /// cgroup isolation with memory/CPU limits.
    CgroupIsolation,
    /// Memory reservation and admission.
    AdmissionReservation,
    /// CPU/memory monitoring.
    Monitoring,
    /// Termination and cancellation.
    Termination,
    /// Build gate participation.
    BuildGate,
    // L2 (provider integration).
    /// A headless (non-interactive) entry point.
    Headless,
    /// The provider requires a PTY.
    PtyRequired,
    /// Structured (machine-readable) output events.
    StructuredOutput,
    /// A session id can be obtained.
    SessionId,
    /// A previous session can be resumed.
    Resume,
    /// Turn-completion (or equivalent) events exist.
    TurnEvents,
    /// Waiting-for-input/approval can be observed.
    WaitingInputSignal,
    /// In-band protocol cancel exists.
    ProtocolCancel,
    /// Hook files/callbacks can report state.
    Hooks,
    /// Documented signal handling (SIGINT/SIGTERM behavior).
    SignalHandling,
}

impl CapabilityKey {
    /// Every capability key (7 L1 + 10 L2).
    pub const ALL: [CapabilityKey; 17] = [
        CapabilityKey::Launch,
        CapabilityKey::ProcessTree,
        CapabilityKey::CgroupIsolation,
        CapabilityKey::AdmissionReservation,
        CapabilityKey::Monitoring,
        CapabilityKey::Termination,
        CapabilityKey::BuildGate,
        CapabilityKey::Headless,
        CapabilityKey::PtyRequired,
        CapabilityKey::StructuredOutput,
        CapabilityKey::SessionId,
        CapabilityKey::Resume,
        CapabilityKey::TurnEvents,
        CapabilityKey::WaitingInputSignal,
        CapabilityKey::ProtocolCancel,
        CapabilityKey::Hooks,
        CapabilityKey::SignalHandling,
    ];

    /// Stable snake_case key name (the serde form).
    pub fn as_str(self) -> &'static str {
        match self {
            CapabilityKey::Launch => "launch",
            CapabilityKey::ProcessTree => "process_tree",
            CapabilityKey::CgroupIsolation => "cgroup_isolation",
            CapabilityKey::AdmissionReservation => "admission_reservation",
            CapabilityKey::Monitoring => "monitoring",
            CapabilityKey::Termination => "termination",
            CapabilityKey::BuildGate => "build_gate",
            CapabilityKey::Headless => "headless",
            CapabilityKey::PtyRequired => "pty_required",
            CapabilityKey::StructuredOutput => "structured_output",
            CapabilityKey::SessionId => "session_id",
            CapabilityKey::Resume => "resume",
            CapabilityKey::TurnEvents => "turn_events",
            CapabilityKey::WaitingInputSignal => "waiting_input_signal",
            CapabilityKey::ProtocolCancel => "protocol_cancel",
            CapabilityKey::Hooks => "hooks",
            CapabilityKey::SignalHandling => "signal_handling",
        }
    }

    /// The compatibility level this key belongs to.
    pub fn level(self) -> CapabilityLevel {
        match self {
            CapabilityKey::Launch
            | CapabilityKey::ProcessTree
            | CapabilityKey::CgroupIsolation
            | CapabilityKey::AdmissionReservation
            | CapabilityKey::Monitoring
            | CapabilityKey::Termination
            | CapabilityKey::BuildGate => CapabilityLevel::L1,
            _ => CapabilityLevel::L2,
        }
    }

    /// True for L2 provider-integration keys.
    pub fn is_l2(self) -> bool {
        matches!(self.level(), CapabilityLevel::L2)
    }
}

/// A provider's capability claims, keyed by [`CapabilityKey`]. Keys with no
/// entry are [`Capability::Unverified`] (see [`Self::get`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilitySet {
    items: BTreeMap<CapabilityKey, Capability>,
}

impl CapabilitySet {
    /// An empty set (everything unverified).
    pub fn new() -> Self {
        Self::default()
    }

    /// Record the claim for one key.
    pub fn insert(&mut self, key: CapabilityKey, capability: Capability) {
        self.items.insert(key, capability);
    }

    /// Builder-style claim.
    pub fn with(mut self, key: CapabilityKey, capability: Capability) -> Self {
        self.insert(key, capability);
        self
    }

    /// Claim for a key; [`Capability::Unverified`] when unclaimed.
    pub fn get(&self, key: CapabilityKey) -> Capability {
        self.items
            .get(&key)
            .copied()
            .unwrap_or(Capability::Unverified)
    }

    /// Claim for a key, if one was recorded.
    pub fn claimed(&self, key: CapabilityKey) -> Option<Capability> {
        self.items.get(&key).copied()
    }

    /// True when every L1 key is [`Capability::Supported`].
    pub fn l1_fully_supported(&self) -> bool {
        CapabilityKey::ALL
            .iter()
            .filter(|key| !key.is_l2())
            .all(|key| self.get(*key).is_supported())
    }

    /// All recorded claims.
    pub fn iter(&self) -> impl Iterator<Item = (CapabilityKey, Capability)> + '_ {
        self.items.iter().map(|(k, v)| (*k, *v))
    }
}

/// Bounded description of where to look for a provider executable.
/// Adapters may only stat these directories in `detect` (no execution of
/// the candidate while detecting, mirroring the v0.1 init probes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectEnv {
    /// Directories searched for the executable (PATH entries).
    pub path_dirs: Vec<PathBuf>,
    /// Executable file name to look for (may be an absolute/relative path).
    pub executable_name: String,
}

/// Result of [`ProviderAdapter::detect`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Detection {
    /// Resolved executable path, when found.
    pub executable: Option<PathBuf>,
    /// Reported version string, when the adapter obtained one.
    pub version: Option<String>,
}

impl Detection {
    /// True when an executable was found.
    pub fn found(&self) -> bool {
        self.executable.is_some()
    }
}

/// What a launch needs from the adapter (ARCHITECTURE §5 `build` input).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchRequest {
    /// Program to run (argv[0] of the plan).
    pub program: String,
    /// Arguments after the program (never a shell string).
    pub args: Vec<String>,
    /// Working directory.
    pub cwd: PathBuf,
    /// I/O mode the provider will see.
    pub mode: IoMode,
    /// Harness session id, when the caller wants it threaded through.
    pub session_id: Option<String>,
}

/// The adapter's launch plan: argv array, cwd, mode and the environment
/// variable names the daemon may pass through (§5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchPlan {
    /// Full argv including argv[0]; never a shell string.
    pub argv: Vec<String>,
    /// Working directory.
    pub cwd: PathBuf,
    /// Environment variable names allowed through (values come from the
    /// daemon/client environment, never from repo config).
    pub env_allowlist: Vec<String>,
    /// I/O mode.
    pub mode: IoMode,
}

/// Where a provider session id comes from (§5 `session`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "value")]
pub enum SessionIdSource {
    /// The provider exposes no session id.
    Unavailable,
    /// Taken from an environment variable with this name.
    EnvironmentVariable(String),
    /// Taken from a structured-output field with this name.
    StructuredOutputField(String),
    /// Supplied by the caller (harness/Vivarium), echoed back by the provider.
    CallerProvided,
}

/// Session support of an adapter (§5 `session`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSupport {
    /// Where the session id is obtained.
    pub source: SessionIdSource,
    /// True when the adapter can build a resume argv.
    pub can_resume: bool,
}

impl SessionSupport {
    /// Frozen v0.1-era stub kept for interface compatibility: always
    /// `None`. Adapters build resume commands through
    /// [`ProviderAdapter::resume`] instead (contract change D91).
    pub fn resume_argv(&self, _session_id: &str) -> Option<Vec<String>> {
        None
    }
}

/// Longest provider session id accepted for a resume (bytes).
pub const MAX_SESSION_ID_LEN: usize = 128;

/// Check that a stored provider session id is safe to place in an argv
/// element: non-empty, at most [`MAX_SESSION_ID_LEN`] bytes, only ASCII
/// letters, digits and `-` `_` `.` `:`, and not starting with `-` (so it
/// can never be read as a flag). The id is always one whole argv element.
pub fn validate_session_id(session_id: &str) -> Result<(), ResumeUnsupported> {
    let reason = if session_id.is_empty() {
        Some("empty")
    } else if session_id.len() > MAX_SESSION_ID_LEN {
        Some("longer than 128 bytes")
    } else if session_id.starts_with('-') {
        Some("starts with '-'")
    } else if !session_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
    {
        Some("contains a character outside [A-Za-z0-9._:-]")
    } else {
        None
    };
    match reason {
        Some(reason) => Err(ResumeUnsupported::InvalidSessionId(reason.to_string())),
        None => Ok(()),
    }
}

/// What a restart restores (D91). Work-file recovery (checkpoint/worktree,
/// ARCHITECTURE §10) is separate and independent of both kinds: it is the
/// daemon's job and never implied by either value here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestartKind {
    /// The provider's own conversation session is resumed with its
    /// session id (LLM conversation recovery).
    SessionResume,
    /// The provider is started again from scratch; no conversation state
    /// is restored.
    ProcessRerun,
}

/// Input to [`ProviderAdapter::resume`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeRequest {
    /// The launch the session came from (same program/cwd/mode).
    pub launch: LaunchRequest,
    /// Provider session id recorded from that run.
    pub session_id: String,
    /// Detection of the executable that will run the resume.
    pub detection: Detection,
}

/// A verified session-resume command: a structured argv, never a shell
/// string. Only [`RestartKind::SessionResume`] plans come from
/// [`ProviderAdapter::resume`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumePlan {
    /// Always [`RestartKind::SessionResume`] for a plan from `resume`.
    pub kind: RestartKind,
    /// The launch plan carrying the resume argv.
    pub plan: LaunchPlan,
}

/// Why an adapter cannot resume a session. Every variant carries enough
/// for a user-facing diagnostic; the daemon then falls back to
/// [`RestartKind::ProcessRerun`] only when the caller allowed it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "detail")]
pub enum ResumeUnsupported {
    /// The provider has no resume feature (upstream lacks it).
    #[error("provider adapter `{0}` does not support session resume")]
    NotSupported(String),
    /// Upstream documents resume but this adapter's resume is not verified
    /// against a real CLI yet (D85), so it is not offered.
    #[error("session resume for provider adapter `{0}` is not verified yet")]
    Unverified(String),
    /// No session id was recorded for the run.
    #[error("no provider session id was recorded for this run")]
    NoSessionId,
    /// The recorded session id is not safe to pass as an argv element.
    #[error("recorded provider session id is invalid: {0}")]
    InvalidSessionId(String),
    /// The executable or version cannot run this adapter's resume form.
    #[error("provider executable cannot resume: {0}")]
    ExecutableUnavailable(String),
}

/// Byte stream an event line came from (§5 `translate` input).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventSource {
    /// Provider stdout.
    Stdout,
    /// Provider stderr.
    Stderr,
    /// Terminal pane capture (Terminal mode heuristic).
    PaneCapture,
    /// A provider hook invocation (`vivarium event`).
    Hook,
}

/// One translated provider event (§5 `translate` output).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderEvent {
    /// Provider/adapter event name (e.g. `turn_completed`).
    pub kind: String,
    /// Session id carried by the event, when present.
    pub session_id: Option<String>,
}

/// One step of a stop sequence (§5 `stop_plan`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopStep {
    /// In-band protocol cancel (e.g. app-server interrupt), if supported.
    ProtocolCancel,
    /// SIGINT.
    Sigint,
    /// SIGTERM.
    Sigterm,
    /// cgroup.kill of the workload group.
    CgroupKill,
}

/// Ordered stop sequence plus the grace period before escalation (§5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopPlan {
    /// Steps in order.
    pub steps: Vec<StopStep>,
    /// Milliseconds to wait for graceful exit before the next step.
    pub grace_ms: u64,
}

impl StopPlan {
    /// Signal-only default: SIGINT → SIGTERM → `cgroup.kill`
    /// (Vivarium enforces this order regardless of provider claims,
    /// PROVIDER_COMPATIBILITY §3).
    pub fn signal_default() -> Self {
        Self {
            steps: vec![StopStep::Sigint, StopStep::Sigterm, StopStep::CgroupKill],
            grace_ms: 5_000,
        }
    }
}

impl Default for StopPlan {
    fn default() -> Self {
        Self::signal_default()
    }
}

/// Adapter failures that the daemon can report without provider branching.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProviderError {
    /// The launch request cannot produce a plan.
    #[error("invalid launch request: {0}")]
    InvalidRequest(String),
    /// No executable at the requested path.
    #[error("provider executable not found: {0}")]
    ExecutableNotFound(PathBuf),
}

/// A provider adapter (ARCHITECTURE §5). Implementations live only in this
/// crate; the daemon selects one by id and never branches on provider names.
pub trait ProviderAdapter: Send + Sync {
    /// Stable adapter id (`"generic"`, `"codex"`, …).
    fn id(&self) -> &'static str;
    /// Locate the provider executable: a bounded stat walk of the given
    /// directories. Any version probe is a separate bounded `--version`
    /// run (ARCHITECTURE §5), never part of the walk itself.
    fn detect(&self, env: &DetectEnv) -> Detection;
    /// Capability claims for this detection/version.
    fn capabilities(&self, detection: &Detection) -> CapabilitySet;
    /// Build the launch plan (argv array only).
    fn build(&self, request: &LaunchRequest) -> Result<LaunchPlan, ProviderError>;
    /// Session-id source and resume support.
    fn session(&self) -> SessionSupport;
    /// Build a verified session-resume command (D91). The default refuses
    /// with [`ResumeUnsupported::NotSupported`]; an adapter overrides it
    /// only once its resume form is verified, and must call
    /// [`validate_session_id`] and keep the id as one whole argv element.
    fn resume(&self, request: &ResumeRequest) -> Result<ResumePlan, ResumeUnsupported> {
        let _ = request;
        Err(ResumeUnsupported::NotSupported(self.id().to_string()))
    }
    /// Translate one output line into a provider event, if recognized.
    fn translate(&self, source: EventSource, line: &[u8]) -> Option<ProviderEvent>;
    /// Ordered stop sequence.
    fn stop_plan(&self) -> StopPlan;
}

/// Ids of every adapter shipped in this crate, in a stable order.
pub const ADAPTER_IDS: [&str; 9] = [
    "generic", "codex", "opencode", "claude", "gemini", "copilot", "qwen", "cursor", "aider",
];

/// Look up an adapter by id in its default shape (D50: callers select by
/// id and never branch on provider names). Shapes that need per-launch
/// settings (e.g. Codex `with_notify`) are built by the caller through the
/// adapter's own constructors.
pub fn adapter(id: &str) -> Option<Box<dyn ProviderAdapter>> {
    let adapter: Box<dyn ProviderAdapter> = match id {
        "generic" => Box::new(GenericAdapter),
        "codex" => Box::new(codex::CodexAdapter::new()),
        "opencode" => Box::new(opencode::OpencodeAdapter::new()),
        "claude" => Box::new(claude::ClaudeAdapter::new()),
        "gemini" => Box::new(gemini::GeminiAdapter::new()),
        "copilot" => Box::new(copilot::CopilotAdapter::new()),
        "qwen" => Box::new(qwen::QwenAdapter::new()),
        "cursor" => Box::new(cursor::CursorAdapter::new()),
        "aider" => Box::new(aider::AiderAdapter::new()),
        _ => return None,
    };
    Some(adapter)
}

/// The `generic` adapter for user-defined CLIs (P-5, D50): L1 works
/// (launch any executable), every L2 capability is
/// [`Capability::Unsupported`], no events, no sessions, signal stop plan.
/// The program is the v0.1 `cmd` string used verbatim as argv[0] (v0.1
/// never splits it; no shell is ever involved). Registration remains a
/// trusted-global-config act (D30) — this adapter adds no registration
/// path of its own.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GenericAdapter;

impl GenericAdapter {
    /// The generic adapter id.
    pub const ID: &'static str = "generic";

    /// Executable name looked up when the caller does not pin one.
    pub fn new() -> Self {
        Self
    }

    fn detect_in(&self, env: &DetectEnv) -> Detection {
        let candidate = Path::new(&env.executable_name);
        let resolved = if candidate.is_absolute() || candidate.components().count() > 1 {
            candidate.to_path_buf()
        } else {
            env.path_dirs
                .iter()
                .map(|dir| dir.join(&env.executable_name))
                .find(|path| is_executable_file(path))
                .unwrap_or_else(|| candidate.to_path_buf())
        };
        if is_executable_file(&resolved) {
            Detection {
                executable: Some(resolved),
                version: None,
            }
        } else {
            Detection {
                executable: None,
                version: None,
            }
        }
    }
}

/// True when `path` is a regular file with any execute bit (unix).
fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

impl ProviderAdapter for GenericAdapter {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn detect(&self, env: &DetectEnv) -> Detection {
        self.detect_in(env)
    }

    fn capabilities(&self, detection: &Detection) -> CapabilitySet {
        let mut set = CapabilitySet::new();
        if detection.found() {
            // L1 fully works for any executable; L2 is upstream-absent by
            // construction for a generic CLI (P-5).
            for key in CapabilityKey::ALL {
                let claim = if key.is_l2() {
                    Capability::Unsupported
                } else {
                    Capability::Supported
                };
                set.insert(key, claim);
            }
        } else {
            for key in CapabilityKey::ALL {
                set.insert(key, Capability::Unavailable);
            }
        }
        set
    }

    fn build(&self, request: &LaunchRequest) -> Result<LaunchPlan, ProviderError> {
        if request.program.trim().is_empty() {
            return Err(ProviderError::InvalidRequest("empty program".to_string()));
        }
        // v0.1 equivalence: the whole `cmd` string is argv[0], never split
        // (integration.rs `prepare_command`, tmux.rs `Command::new`), so an
        // executable path containing spaces keeps working.
        let mut argv = vec![request.program.clone()];
        argv.extend(request.args.iter().cloned());
        Ok(LaunchPlan {
            argv,
            cwd: request.cwd.clone(),
            // The daemon supplies its base allowlist; the generic adapter
            // declares no provider-specific keys.
            env_allowlist: Vec::new(),
            mode: request.mode,
        })
    }

    fn session(&self) -> SessionSupport {
        SessionSupport {
            source: SessionIdSource::Unavailable,
            can_resume: false,
        }
    }

    fn translate(&self, _source: EventSource, _line: &[u8]) -> Option<ProviderEvent> {
        // Generic: no structured events are recognized.
        None
    }

    fn stop_plan(&self) -> StopPlan {
        StopPlan::signal_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn request() -> LaunchRequest {
        LaunchRequest {
            program: "mycli".into(),
            args: vec!["--flag".into(), "a b".into()],
            cwd: PathBuf::from("/tmp/work"),
            mode: IoMode::Stdio,
            session_id: None,
        }
    }

    #[test]
    fn capability_keys_cover_l1_and_l2_without_gaps() {
        assert_eq!(CapabilityKey::ALL.len(), 17);
        let l1: Vec<_> = CapabilityKey::ALL.iter().filter(|k| !k.is_l2()).collect();
        let l2: Vec<_> = CapabilityKey::ALL.iter().filter(|k| k.is_l2()).collect();
        assert_eq!(l1.len(), 7);
        assert_eq!(l2.len(), 10);
        // Keys are unique and serialize snake_case.
        let mut seen = std::collections::BTreeSet::new();
        for key in CapabilityKey::ALL {
            assert!(seen.insert(key.as_str()), "duplicate {}", key.as_str());
            assert_eq!(
                serde_json::to_string(&key).unwrap(),
                format!("\"{}\"", key.as_str())
            );
        }
        assert_eq!(
            CapabilityKey::StructuredOutput.as_str(),
            "structured_output"
        );
        assert_eq!(
            CapabilityKey::WaitingInputSignal.as_str(),
            "waiting_input_signal"
        );
    }

    #[test]
    fn capability_set_defaults_to_unverified() {
        let set = CapabilitySet::new();
        assert_eq!(set.get(CapabilityKey::Headless), Capability::Unverified);
        assert_eq!(set.claimed(CapabilityKey::Headless), None);
        assert!(!set.l1_fully_supported());
        let set = set.with(CapabilityKey::Launch, Capability::Supported);
        assert!(set.get(CapabilityKey::Launch).is_supported());
        assert!(!Capability::Unverified.is_supported());
    }

    #[test]
    fn generic_build_is_argv_array_never_shell() {
        let adapter: Box<dyn ProviderAdapter> = Box::new(GenericAdapter::new());
        assert_eq!(adapter.id(), "generic");
        let plan = adapter.build(&request()).unwrap();
        assert_eq!(plan.argv, vec!["mycli", "--flag", "a b"]);
        assert_eq!(plan.cwd, PathBuf::from("/tmp/work"));
        assert_eq!(plan.mode, IoMode::Stdio);
        assert!(plan.env_allowlist.is_empty());
        let empty = LaunchRequest {
            program: "  ".into(),
            ..request()
        };
        assert!(matches!(
            adapter.build(&empty),
            Err(ProviderError::InvalidRequest(_))
        ));
    }

    #[test]
    fn generic_build_keeps_cmd_string_verbatim_as_argv0() {
        // v0.1 execs the whole `cmd` string as the program path and never
        // splits it: a path with spaces must stay one argv entry.
        let adapter = GenericAdapter::new();
        let spaced = LaunchRequest {
            program: "/mnt/c/Program Files/My CLI/cli.exe".into(),
            args: vec!["tail".into()],
            ..request()
        };
        let plan = adapter.build(&spaced).unwrap();
        assert_eq!(
            plan.argv,
            vec!["/mnt/c/Program Files/My CLI/cli.exe", "tail"]
        );
    }

    #[test]
    fn generic_detect_finds_executable_in_path_dirs() {
        let dir =
            std::env::temp_dir().join(format!("vv-generic-test-{}-detect", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("mycli");
        fs::write(&exe, b"#!/bin/sh\ntrue\n").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        let adapter = GenericAdapter::new();
        let env = DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "mycli".into(),
        };
        let detection = adapter.detect(&env);
        assert_eq!(detection.executable, Some(exe.clone()));
        assert!(detection.found());

        let missing = adapter.detect(&DetectEnv {
            path_dirs: vec![dir.clone()],
            executable_name: "no-such-cli".into(),
        });
        assert!(!missing.found());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn generic_capabilities_l1_supported_l2_unsupported_when_found() {
        let adapter = GenericAdapter::new();
        let found = Detection {
            executable: Some(PathBuf::from("/bin/mycli")),
            version: None,
        };
        let set = adapter.capabilities(&found);
        assert!(set.l1_fully_supported());
        for key in CapabilityKey::ALL {
            let want = if key.is_l2() {
                Capability::Unsupported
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
        assert!(!set.l1_fully_supported());
        for key in CapabilityKey::ALL {
            assert_eq!(set.get(key), Capability::Unavailable, "{}", key.as_str());
        }
    }

    #[test]
    fn generic_session_translate_and_stop_plan() {
        let adapter = GenericAdapter::new();
        let session = adapter.session();
        assert_eq!(session.source, SessionIdSource::Unavailable);
        assert!(!session.can_resume);
        assert_eq!(session.resume_argv("abc"), None);
        let request = ResumeRequest {
            launch: LaunchRequest {
                program: "agent".into(),
                args: Vec::new(),
                cwd: PathBuf::from("/tmp"),
                mode: IoMode::Terminal,
                session_id: None,
            },
            session_id: "abc".into(),
            detection: Detection {
                executable: None,
                version: None,
            },
        };
        assert_eq!(
            GenericAdapter.resume(&request),
            Err(ResumeUnsupported::NotSupported("generic".into()))
        );
        assert_eq!(
            adapter.translate(EventSource::Stdout, b"{\"type\":\"x\"}"),
            None
        );
        assert_eq!(adapter.translate(EventSource::PaneCapture, b"hello"), None);
        let stop = adapter.stop_plan();
        assert_eq!(
            stop.steps,
            vec![StopStep::Sigint, StopStep::Sigterm, StopStep::CgroupKill]
        );
        assert_eq!(stop.grace_ms, 5_000);
    }

    #[test]
    fn session_id_validation_rejects_unsafe_ids() {
        assert_eq!(validate_session_id("0199a-b_c.d:e"), Ok(()));
        for bad in ["", "-r", "a b", "a;b", "$(x)", "a/b", "é"] {
            assert!(
                matches!(
                    validate_session_id(bad),
                    Err(ResumeUnsupported::InvalidSessionId(_))
                ),
                "{bad:?} must be rejected"
            );
        }
        let long = "a".repeat(MAX_SESSION_ID_LEN + 1);
        assert!(validate_session_id(&long).is_err());
        assert_eq!(validate_session_id(&"a".repeat(MAX_SESSION_ID_LEN)), Ok(()));
    }

    #[test]
    fn restart_kind_and_diagnostics_serialize_stably() {
        assert_eq!(
            serde_json::to_string(&RestartKind::SessionResume).unwrap(),
            "\"session_resume\""
        );
        assert_eq!(
            serde_json::to_string(&RestartKind::ProcessRerun).unwrap(),
            "\"process_rerun\""
        );
        let err = ResumeUnsupported::Unverified("codex".into());
        assert_eq!(
            serde_json::to_string(&err).unwrap(),
            r#"{"kind":"unverified","detail":"codex"}"#
        );
        assert_eq!(
            err.to_string(),
            "session resume for provider adapter `codex` is not verified yet"
        );
    }

    #[test]
    fn registry_ids_match_adapters() {
        for id in ADAPTER_IDS {
            let adapter = adapter(id).expect("registered adapter");
            assert_eq!(adapter.id(), id);
        }
        assert!(adapter("unknown").is_none());
    }
}
