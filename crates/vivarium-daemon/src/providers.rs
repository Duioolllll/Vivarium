//! Daemon-side provider boundary for restart-after-eviction (W-3, W-4,
//! D50, D84, D85, D91).
//!
//! This is the ONLY daemon module that imports `vivarium-providers`. It
//! owns adapter lookup by the configured provider name and the
//! conversions between daemon records and the contract's
//! `LaunchRequest`/`ResumeRequest`. Engine code calls this module; no
//! other daemon file learns provider names or adapter details. The v0.1
//! launch path (`prepare_command`) is not rewired through adapters: an
//! adapter's `build` is consulted only for a `CallerProvided` session id,
//! and an adapter's `resume` plan only replaces the argv when one exists.
//! With every shipped adapter (session source `Unavailable`, default
//! `NotSupported` resume) the launch argv is exactly the v0.1 argv.
//!
//! The restart decision itself is a pure function ([`decide_restart`])
//! over the adapter's resume outcome, the recorded session id, the
//! work-file recovery status and the caller policy. The three recoveries
//! of W-3 stay separate: a session resume never implies work-file
//! recovery and vice versa; [`WorkFileStatus`] is passed through
//! untouched by the decision.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use vivarium_core::runtime_model::IoMode;
use vivarium_providers::{
    adapter as registry_adapter, validate_session_id, Detection, LaunchRequest, ProviderAdapter,
    ProviderEvent, RestartKind, ResumePlan, ResumeRequest, ResumeUnsupported, SessionIdSource,
};
#[cfg(test)]
use vivarium_providers::{
    Capability, CapabilityKey, CapabilitySet, DetectEnv, EventSource, LaunchPlan, ProviderError,
};

/// Select the adapter for a configured agent name (D50: selection by id,
/// no provider-name branching outside this module). Names that are not
/// adapter ids fall back to the `generic` adapter, matching the
/// inference rule of ARCHITECTURE §6 (unknown name -> `generic`).
#[cfg(test)]
pub fn adapter_for(provider: &str) -> Box<dyn ProviderAdapter> {
    if provider == MockAdapter::ID {
        return Box::new(MockAdapter);
    }
    registry_adapter(provider)
        .unwrap_or_else(|| registry_adapter("generic").expect("generic adapter is registered"))
}

#[cfg(not(test))]
pub fn adapter_for(provider: &str) -> Box<dyn ProviderAdapter> {
    registry_adapter(provider)
        .unwrap_or_else(|| registry_adapter("generic").expect("generic adapter is registered"))
}

/// Canonical adapter id for a configured agent name, for callers that
/// need only the resolved id (exec admission records it). Name-based
/// selection stays inside this module (D50).
pub(crate) fn adapter_id_for(provider: &str) -> String {
    adapter_for(provider).id().to_string()
}

/// Work-file recovery status of a restart (W-3), decided by the caller
/// from the checkpoint taken at eviction. Kept separate from
/// [`RestartKind`]: neither implies the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WorkFileStatus {
    /// A completed checkpoint snapshot preserves the work files.
    PreservedByCheckpoint,
    /// No checkpoint recovery applies (e.g. a user-initiated restart).
    NotApplicable,
    /// Whether the work files are preserved is not known (e.g. eviction
    /// without a checkpoint, or rows predating this field).
    Unknown,
}

impl WorkFileStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            WorkFileStatus::PreservedByCheckpoint => "preserved_by_checkpoint",
            WorkFileStatus::NotApplicable => "not_applicable",
            WorkFileStatus::Unknown => "unknown",
        }
    }

    pub(crate) fn from_name(name: &str) -> Option<WorkFileStatus> {
        match name {
            "preserved_by_checkpoint" => Some(WorkFileStatus::PreservedByCheckpoint),
            "not_applicable" => Some(WorkFileStatus::NotApplicable),
            "unknown" => Some(WorkFileStatus::Unknown),
            _ => None,
        }
    }
}

/// Stable text form of a restart kind (the serde names of the contract).
pub(crate) fn restart_kind_name(kind: RestartKind) -> &'static str {
    match kind {
        RestartKind::SessionResume => "session_resume",
        RestartKind::ProcessRerun => "process_rerun",
    }
}

/// Inverse of [`restart_kind_name`].
pub(crate) fn restart_kind_from_name(name: &str) -> Option<RestartKind> {
    match name {
        "session_resume" => Some(RestartKind::SessionResume),
        "process_rerun" => Some(RestartKind::ProcessRerun),
        _ => None,
    }
}

/// Restart context recorded on the agent when a run ends by eviction or
/// is queued again by `resume`, and consumed by the next launch. Only
/// the work-file status travels with it: the session id and the resume
/// outcome are read fresh from the store at launch time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PendingRestart {
    pub work_files: WorkFileStatus,
}

/// What the caller allows when a verified session resume is not
/// possible (ARCHITECTURE §10: a process re-run only when allowed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RestartPolicy {
    /// Fall back to the v0.1 process re-run (eviction re-admission and
    /// user `resume` both use this, preserving v0.1 behaviour).
    AllowProcessRerun,
    /// Refuse to restart without a verified session resume.
    #[allow(dead_code)]
    // constructed by tests/future exec policy; engine uses AllowProcessRerun
    RequireSessionResume,
}

/// Outcome of asking an adapter to resume, as seen by the pure
/// decision function. `resume` is called only when a session id is
/// recorded and valid; the other variants describe why it was not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ResumeOutcome {
    /// The adapter returned a resume plan.
    Plan(ResumePlan),
    /// The adapter refused with a structured diagnostic.
    Unsupported(ResumeUnsupported),
    /// No session id was recorded for the previous run; `resume` was
    /// not called.
    NoSessionId,
    /// The recorded session id failed validation; `resume` was not
    /// called. The payload is the validation detail.
    InvalidSessionId(String),
}

/// The restart decision: which kind, on the strength of what plan,
/// with which diagnostic when a resume was not possible, plus the
/// work-file status passed through unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RestartDecision {
    pub kind: RestartKind,
    /// Present exactly when `kind` is [`RestartKind::SessionResume`].
    pub plan: Option<ResumePlan>,
    /// Why a resume was not possible, when that is known.
    pub diagnostic: Option<ResumeUnsupported>,
    /// Work-file recovery, independent of `kind`.
    pub work_files: WorkFileStatus,
    /// Whether a process re-run is permitted by the caller policy.
    /// Always true for a session resume.
    pub rerun_allowed: bool,
}

/// Pure restart decision (W-4). `recorded_session_id` is the id
/// recorded for the previous run; a resume plan is accepted only when
/// it is a session-resume plan whose argv carries that id as exactly
/// one whole element (session ids are always one argv element, never
/// part of a shell string).
pub(crate) fn decide_restart(
    outcome: &ResumeOutcome,
    recorded_session_id: Option<&str>,
    work_files: WorkFileStatus,
    policy: RestartPolicy,
) -> RestartDecision {
    let rerun_allowed = policy == RestartPolicy::AllowProcessRerun;
    let rerun = |diagnostic: ResumeUnsupported| RestartDecision {
        kind: RestartKind::ProcessRerun,
        plan: None,
        diagnostic: Some(diagnostic),
        work_files,
        rerun_allowed,
    };
    match outcome {
        ResumeOutcome::Plan(plan) => {
            let problem = if plan.kind != RestartKind::SessionResume {
                Some("adapter returned a resume plan whose kind is not session_resume")
            } else if plan.plan.argv.is_empty() {
                Some("adapter returned an empty resume argv")
            } else {
                match recorded_session_id {
                    Some(id)
                        if plan
                            .plan
                            .argv
                            .iter()
                            .filter(|arg| arg.as_str() == id)
                            .count()
                            == 1 =>
                    {
                        None
                    }
                    _ => Some(
                        "resume argv does not carry the recorded session id \
                         as exactly one argv element",
                    ),
                }
            };
            match problem {
                None => RestartDecision {
                    kind: RestartKind::SessionResume,
                    plan: Some(plan.clone()),
                    diagnostic: None,
                    work_files,
                    rerun_allowed: true,
                },
                Some(detail) => rerun(ResumeUnsupported::ExecutableUnavailable(detail.into())),
            }
        }
        ResumeOutcome::Unsupported(error) => rerun(error.clone()),
        ResumeOutcome::NoSessionId => rerun(ResumeUnsupported::NoSessionId),
        ResumeOutcome::InvalidSessionId(detail) => {
            rerun(ResumeUnsupported::InvalidSessionId(detail.clone()))
        }
    }
}

/// Daemon record -> contract launch request. The v0.1 launch is a
/// Terminal (tmux) launch, hence [`IoMode::Tty`]; v0.1 carries no user
/// args beyond the configured command, so `args` is empty.
pub(crate) fn launch_request(
    program: &str,
    cwd: &Path,
    session_id: Option<String>,
) -> LaunchRequest {
    LaunchRequest {
        program: program.to_string(),
        args: Vec::new(),
        cwd: cwd.to_path_buf(),
        mode: IoMode::Tty,
        session_id,
    }
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

fn detection_in(path_dirs: &[PathBuf], name: &str) -> Detection {
    let candidate = Path::new(name);
    let resolved = if candidate.is_absolute() || candidate.components().count() > 1 {
        candidate.to_path_buf()
    } else {
        path_dirs
            .iter()
            .map(|dir| dir.join(name))
            .find(|path| is_executable_file(path))
            .unwrap_or_else(|| candidate.to_path_buf())
    };
    Detection {
        executable: is_executable_file(&resolved).then_some(resolved),
        version: None,
    }
}

/// Stat-only detection for the configured command (PATH search or the
/// path itself). Deliberately no `--version` probe here: the daemon
/// never spawns a provider just to decide a restart. Version-sensitive
/// resume forms are D85 verification work.
pub(crate) fn detection_for(cmd: &str) -> Detection {
    let path_dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).collect())
        .unwrap_or_default();
    detection_in(&path_dirs, cmd)
}

/// Ask `adapter` to resume `recorded_session_id`, but only when an id
/// is recorded and passes [`validate_session_id`]. The id reaches the
/// adapter as the request's `session_id` and, for adapters that keep
/// it, as one whole argv element of the returned plan.
pub(crate) fn resume_outcome(
    adapter: &dyn ProviderAdapter,
    cmd: &str,
    worktree: &Path,
    recorded_session_id: Option<&str>,
) -> ResumeOutcome {
    let Some(session_id) = recorded_session_id else {
        return ResumeOutcome::NoSessionId;
    };
    if let Err(ResumeUnsupported::InvalidSessionId(detail)) = validate_session_id(session_id) {
        return ResumeOutcome::InvalidSessionId(detail);
    }
    let request = ResumeRequest {
        launch: launch_request(cmd, worktree, Some(session_id.to_string())),
        session_id: session_id.to_string(),
        detection: detection_for(cmd),
    };
    match adapter.resume(&request) {
        Ok(plan) => ResumeOutcome::Plan(plan),
        Err(error) => ResumeOutcome::Unsupported(error),
    }
}

/// Build a launch argv carrying a fresh caller-provided session id.
/// Returns the argv and the generated id, or `None` when no id could
/// be generated or the adapter refused the request (the caller then
/// keeps the v0.1 argv and records no session id for the run).
pub(crate) fn caller_provided_launch(
    adapter: &dyn ProviderAdapter,
    cmd: &str,
    worktree: &Path,
) -> Option<(Vec<String>, String)> {
    let session_id = generated_session_id()?;
    let plan = adapter
        .build(&launch_request(cmd, worktree, Some(session_id.clone())))
        .ok()?;
    Some((plan.argv, session_id))
}

/// Generate a fresh caller-provided session id (UUIDv4-shaped, from
/// `getrandom`). Returns `None` only when the OS RNG is unavailable;
/// the id always passes [`validate_session_id`].
pub(crate) fn generated_session_id() -> Option<String> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).ok()?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let id = format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    );
    validate_session_id(&id).ok().map(|()| id)
}

fn captured(candidate: &str) -> Option<String> {
    validate_session_id(candidate)
        .ok()
        .map(|()| candidate.to_string())
}

/// Session id from an environment variable, for
/// [`SessionIdSource::EnvironmentVariable`]. The v0.1 daemon has no
/// workload-byte-path and does not read workload environments, so no
/// shipped adapter yields one today; this is the conversion the exec
/// integration will call with values it observes.
#[allow(dead_code)]
pub(crate) fn session_id_from_environment(
    source: &SessionIdSource,
    get: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    match source {
        SessionIdSource::EnvironmentVariable(name) => get(name).and_then(|v| captured(&v)),
        _ => None,
    }
}

/// Session id from a structured-output field, for
/// [`SessionIdSource::StructuredOutputField`]. Same reachability note
/// as [`session_id_from_environment`].
#[allow(dead_code)]
pub(crate) fn session_id_from_field(
    source: &SessionIdSource,
    value: &serde_json::Value,
) -> Option<String> {
    match source {
        SessionIdSource::StructuredOutputField(name) => {
            value.get(name).and_then(|v| v.as_str()).and_then(captured)
        }
        _ => None,
    }
}

/// Session id carried by a translated provider event
/// ([`ProviderEvent::session_id`]). Same reachability note as
/// [`session_id_from_environment`].
#[allow(dead_code)]
pub(crate) fn session_id_from_event(event: &ProviderEvent) -> Option<String> {
    event.session_id.as_deref().and_then(captured)
}

/// Test-only adapter for `vivarium-mock-agent` (W-4 proof without real
/// AI calls). Never shipped as a provider: compiled only under
/// `cfg(test)`, absent from `ADAPTER_IDS`, and reached only through
/// this module's test lookup. Its session source is `CallerProvided`
/// (Vivarium generates the id and passes `--session-id <id>` at launch
/// via `build`); `resume` returns `--resume <id>` as two argv elements.
#[cfg(test)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct MockAdapter;

#[cfg(test)]
impl MockAdapter {
    pub(crate) const ID: &'static str = "mock";
}

#[cfg(test)]
impl ProviderAdapter for MockAdapter {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn detect(&self, env: &DetectEnv) -> Detection {
        detection_in(&env.path_dirs, &env.executable_name)
    }

    fn capabilities(&self, detection: &Detection) -> CapabilitySet {
        let mut set = CapabilitySet::new();
        for key in CapabilityKey::ALL {
            let claim = if !detection.found() {
                Capability::Unavailable
            } else if key.is_l2() {
                match key {
                    CapabilityKey::SessionId | CapabilityKey::Resume => Capability::Supported,
                    _ => Capability::Unverified,
                }
            } else {
                Capability::Supported
            };
            set.insert(key, claim);
        }
        set
    }

    fn build(&self, request: &LaunchRequest) -> Result<LaunchPlan, ProviderError> {
        if request.program.trim().is_empty() {
            return Err(ProviderError::InvalidRequest("empty program".into()));
        }
        let mut argv = vec![request.program.clone()];
        if let Some(session_id) = &request.session_id {
            validate_session_id(session_id)
                .map_err(|e| ProviderError::InvalidRequest(e.to_string()))?;
            argv.push("--session-id".into());
            argv.push(session_id.clone());
        }
        argv.extend(request.args.iter().cloned());
        Ok(LaunchPlan {
            argv,
            cwd: request.cwd.clone(),
            env_allowlist: Vec::new(),
            mode: request.mode,
        })
    }

    fn session(&self) -> vivarium_providers::SessionSupport {
        vivarium_providers::SessionSupport {
            source: SessionIdSource::CallerProvided,
            can_resume: true,
        }
    }

    fn resume(&self, request: &ResumeRequest) -> Result<ResumePlan, ResumeUnsupported> {
        validate_session_id(&request.session_id)?;
        if !request.detection.found() {
            return Err(ResumeUnsupported::ExecutableUnavailable(
                "mock executable was not detected".into(),
            ));
        }
        let mut argv = vec![request.launch.program.clone(), "--resume".into()];
        argv.push(request.session_id.clone());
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
        if !matches!(source, EventSource::Stdout | EventSource::PaneCapture) {
            return None;
        }
        // The mock's `plain` protocol opens with `session: <id> ...`.
        let text = std::str::from_utf8(line).ok()?;
        let id = text.strip_prefix("session: ")?.split_whitespace().next()?;
        Some(ProviderEvent {
            kind: "session".into(),
            session_id: captured(id),
        })
    }

    fn stop_plan(&self) -> vivarium_providers::StopPlan {
        vivarium_providers::StopPlan::signal_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(argv: &[&str]) -> ResumePlan {
        ResumePlan {
            kind: RestartKind::SessionResume,
            plan: LaunchPlan {
                argv: argv.iter().map(|a| a.to_string()).collect(),
                cwd: PathBuf::from("/tmp/work"),
                env_allowlist: Vec::new(),
                mode: IoMode::Tty,
            },
        }
    }

    #[test]
    fn decision_table_resume_and_rerun() {
        let work = WorkFileStatus::PreservedByCheckpoint;
        let allow = RestartPolicy::AllowProcessRerun;

        // A verified plan carrying the id as one element resumes.
        let decision = decide_restart(
            &ResumeOutcome::Plan(plan(&["agg", "--resume", "s-1"])),
            Some("s-1"),
            work,
            allow,
        );
        assert_eq!(decision.kind, RestartKind::SessionResume);
        assert_eq!(
            decision.plan.as_ref().unwrap().plan.argv,
            vec!["agg", "--resume", "s-1"]
        );
        assert_eq!(decision.diagnostic, None);
        assert_eq!(decision.work_files, work);
        assert!(decision.rerun_allowed);

        // Every refusal shape re-runs under the allow policy, with its
        // diagnostic, and work-file status untouched.
        for (outcome, recorded, want) in [
            (
                ResumeOutcome::NoSessionId,
                None,
                ResumeUnsupported::NoSessionId,
            ),
            (
                ResumeOutcome::InvalidSessionId("empty".into()),
                Some("-bad"),
                ResumeUnsupported::InvalidSessionId("empty".into()),
            ),
            (
                ResumeOutcome::Unsupported(ResumeUnsupported::NotSupported("codex".into())),
                Some("s-1"),
                ResumeUnsupported::NotSupported("codex".into()),
            ),
            (
                ResumeOutcome::Unsupported(ResumeUnsupported::Unverified("claude".into())),
                Some("s-1"),
                ResumeUnsupported::Unverified("claude".into()),
            ),
            (
                ResumeOutcome::Unsupported(ResumeUnsupported::ExecutableUnavailable("x".into())),
                Some("s-1"),
                ResumeUnsupported::ExecutableUnavailable("x".into()),
            ),
        ] {
            let decision = decide_restart(&outcome, recorded, work, allow);
            assert_eq!(decision.kind, RestartKind::ProcessRerun, "{outcome:?}");
            assert_eq!(decision.plan, None);
            assert_eq!(decision.diagnostic.as_ref(), Some(&want), "{outcome:?}");
            assert_eq!(decision.work_files, work);
            assert!(decision.rerun_allowed);
        }
    }

    #[test]
    fn decision_rejects_malformed_plans_and_honours_require_policy() {
        let work = WorkFileStatus::Unknown;
        let allow = RestartPolicy::AllowProcessRerun;
        let mut wrong_kind = plan(&["agg", "--resume", "s-1"]);
        wrong_kind.kind = RestartKind::ProcessRerun;
        for outcome in [
            ResumeOutcome::Plan(wrong_kind),
            ResumeOutcome::Plan(plan(&[])),
            ResumeOutcome::Plan(plan(&["agg", "--resume"])),
            ResumeOutcome::Plan(plan(&["agg", "--resume=s-1"])),
            ResumeOutcome::Plan(plan(&["agg", "--resume", "s-1", "s-1"])),
            ResumeOutcome::Plan(plan(&["agg", "--resume", "other"])),
        ] {
            let decision = decide_restart(&outcome, Some("s-1"), work, allow);
            assert_eq!(decision.kind, RestartKind::ProcessRerun, "{outcome:?}");
            assert!(matches!(
                decision.diagnostic,
                Some(ResumeUnsupported::ExecutableUnavailable(_))
            ));
            assert_eq!(decision.work_files, work);
        }
        // A plan with no recorded id to carry is refused too.
        let decision = decide_restart(
            &ResumeOutcome::Plan(plan(&["agg", "--resume", "s-1"])),
            None,
            work,
            allow,
        );
        assert_eq!(decision.kind, RestartKind::ProcessRerun);

        // RequireSessionResume never allows the re-run fallback.
        for outcome in [
            ResumeOutcome::NoSessionId,
            ResumeOutcome::Unsupported(ResumeUnsupported::NotSupported("codex".into())),
        ] {
            let decision = decide_restart(
                &outcome,
                Some("s-1"),
                work,
                RestartPolicy::RequireSessionResume,
            );
            assert_eq!(decision.kind, RestartKind::ProcessRerun);
            assert!(!decision.rerun_allowed);
            assert!(decision.diagnostic.is_some());
            assert_eq!(decision.work_files, work);
        }
        // ...but a verified plan still resumes under it.
        let decision = decide_restart(
            &ResumeOutcome::Plan(plan(&["agg", "--resume", "s-1"])),
            Some("s-1"),
            work,
            RestartPolicy::RequireSessionResume,
        );
        assert_eq!(decision.kind, RestartKind::SessionResume);
        assert!(decision.rerun_allowed);
    }

    #[test]
    fn work_file_status_is_independent_of_resume_outcome() {
        for work in [
            WorkFileStatus::PreservedByCheckpoint,
            WorkFileStatus::NotApplicable,
            WorkFileStatus::Unknown,
        ] {
            let resumed = decide_restart(
                &ResumeOutcome::Plan(plan(&["agg", "--resume", "s-1"])),
                Some("s-1"),
                work,
                RestartPolicy::AllowProcessRerun,
            );
            assert_eq!(resumed.kind, RestartKind::SessionResume);
            assert_eq!(resumed.work_files, work);
            let rerun = decide_restart(
                &ResumeOutcome::NoSessionId,
                None,
                work,
                RestartPolicy::AllowProcessRerun,
            );
            assert_eq!(rerun.kind, RestartKind::ProcessRerun);
            assert_eq!(rerun.work_files, work);
        }
    }

    #[test]
    fn resume_outcome_calls_adapter_only_with_a_valid_recorded_id() {
        let worktree = Path::new("/tmp/work");
        let mock = MockAdapter;
        // No recorded id: resume not called (mock would have answered).
        assert_eq!(
            resume_outcome(&mock, "/bin/agg", worktree, None),
            ResumeOutcome::NoSessionId
        );
        // Invalid recorded id: resume not called.
        assert!(matches!(
            resume_outcome(&mock, "/bin/agg", worktree, Some("-bad")),
            ResumeOutcome::InvalidSessionId(_)
        ));
        assert!(matches!(
            resume_outcome(&mock, "/bin/agg", worktree, Some("a b")),
            ResumeOutcome::InvalidSessionId(_)
        ));
        // Valid id + detected executable (this test binary exists):
        // the mock plan carries --resume <id> as two elements.
        let exe = std::env::current_exe().unwrap();
        let exe = exe.to_str().unwrap().to_string();
        match resume_outcome(&mock, &exe, worktree, Some("s-1")) {
            ResumeOutcome::Plan(plan) => {
                assert_eq!(plan.kind, RestartKind::SessionResume);
                assert_eq!(plan.plan.argv, vec![exe.as_str(), "--resume", "s-1"]);
            }
            other => panic!("expected plan, got {other:?}"),
        }
        // Undetected executable: the mock refuses structurally.
        assert!(matches!(
            resume_outcome(&mock, "/nonexistent/agg-bin", worktree, Some("s-1")),
            ResumeOutcome::Unsupported(ResumeUnsupported::ExecutableUnavailable(_))
        ));
    }

    #[test]
    fn real_adapters_keep_default_not_supported_resume() {
        let worktree = Path::new("/tmp/work");
        for id in vivarium_providers::ADAPTER_IDS {
            let adapter = adapter_for(id);
            assert_eq!(adapter.id(), id);
            assert_eq!(adapter.session().source, SessionIdSource::Unavailable);
            assert!(!adapter.session().can_resume);
            assert_eq!(
                resume_outcome(adapter.as_ref(), "/bin/agg", worktree, Some("s-1")),
                ResumeOutcome::Unsupported(ResumeUnsupported::NotSupported(id.into())),
                "{id}"
            );
            assert_eq!(
                resume_outcome(adapter.as_ref(), "/bin/agg", worktree, None),
                ResumeOutcome::NoSessionId,
                "{id}"
            );
        }
        // Unknown agent names select the generic adapter (ARCH §6).
        assert_eq!(adapter_for("custom-name").id(), "generic");
        assert_eq!(adapter_for("codex").id(), "codex");
    }

    #[test]
    fn mock_build_and_translate() {
        let mock = MockAdapter;
        assert_eq!(mock.session().source, SessionIdSource::CallerProvided);
        assert!(mock.session().can_resume);
        let with_id = mock
            .build(&launch_request(
                "/bin/agg",
                Path::new("/tmp"),
                Some("s-1".into()),
            ))
            .unwrap();
        assert_eq!(with_id.argv, vec!["/bin/agg", "--session-id", "s-1"]);
        let without = mock
            .build(&launch_request("/bin/agg", Path::new("/tmp"), None))
            .unwrap();
        assert_eq!(without.argv, vec!["/bin/agg"]);
        assert!(mock
            .build(&launch_request(
                "/bin/agg",
                Path::new("/tmp"),
                Some("-x".into())
            ))
            .is_err());
        let event = mock
            .translate(
                EventSource::Stdout,
                b"session: abc-123 resumed=false prior_turns=0 turn=1",
            )
            .unwrap();
        assert_eq!(event.session_id.as_deref(), Some("abc-123"));
        assert_eq!(session_id_from_event(&event).as_deref(), Some("abc-123"));
        assert_eq!(mock.translate(EventSource::Stdout, b"turn: started"), None);
    }

    #[test]
    fn capture_helpers_validate() {
        let env_source = SessionIdSource::EnvironmentVariable("SESS".into());
        assert_eq!(
            session_id_from_environment(&env_source, &|name| {
                (name == "SESS").then(|| "s-1".to_string())
            })
            .as_deref(),
            Some("s-1")
        );
        assert_eq!(
            session_id_from_environment(&env_source, &|_| Some("a b".into())),
            None
        );
        assert_eq!(
            session_id_from_environment(&SessionIdSource::CallerProvided, &|_| Some("s-1".into())),
            None
        );
        let field = SessionIdSource::StructuredOutputField("session_id".into());
        assert_eq!(
            session_id_from_field(&field, &serde_json::json!({"session_id": "s-2"})).as_deref(),
            Some("s-2")
        );
        assert_eq!(
            session_id_from_field(&field, &serde_json::json!({"session_id": 3})),
            None
        );
        assert_eq!(
            session_id_from_event(&ProviderEvent {
                kind: "x".into(),
                session_id: Some("-bad".into()),
            }),
            None
        );
        let generated = generated_session_id().expect("OS RNG available in tests");
        assert_eq!(validate_session_id(&generated), Ok(()));
        assert_eq!(generated.len(), 36);
    }

    #[test]
    fn detection_for_is_stat_only() {
        assert_eq!(
            detection_for("/nonexistent/definitely-not-here").executable,
            None
        );
        let exe = std::env::current_exe().unwrap();
        assert_eq!(detection_for(exe.to_str().unwrap()).executable, Some(exe));
        assert!(MockAdapter.session().can_resume);
    }
}
