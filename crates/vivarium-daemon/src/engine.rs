mod detect;
mod enforce;
mod gating;
mod spawn;
mod work;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use chrono::{Local, SecondsFormat};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use vivarium_core::admission::{
    Admission, AdmissionSample, AvailableMemory, Decision, Job, MemoryDecision, Reason,
};
use vivarium_core::config::{
    AdmissionConfig, AgentConfig, Config, ResourceSource, ResourceSources, MB, MIN_CPU_MAX_CORES,
    MIN_MEMORY_MAX_MB,
};
use vivarium_core::gate::{BuildCgroup, BuildGate, BuildUsage};
use vivarium_core::history::{
    active_bound, quantile, BinaryIdentity, CommandSignature, SampleOutcome,
};
use vivarium_core::pressure::PressureController;
use vivarium_core::runtime_model::{
    ExecutionMode, IoMode, Launch as LaunchKindModel, Placement, RpcErrorCode,
};
use vivarium_core::{
    AgentId, AgentState, Capabilities, CgroupUsage, Event, HostMemory, Limits, MemoryEvents,
    Metric, OwnershipRecord, Platform, Priority, MIB,
};

use vivarium_sys::worktree::{
    self, CheckpointRegistration, RestoreOutcome, RestorePlan, RestoreUpdate,
};

use crate::integration::{
    binary_identity, executable, load_config, prepare_command, retire_shims, Paths, RETIRED_SHIMS,
};
use crate::providers::{adapter_id_for, PendingRestart, WorkFileStatus};
use crate::rpc::{Message, Reply, RpcError, Socket};
use crate::store::{
    Agent, FinishedSample, NewReservation, ReservationError, StopIntent, Store, Throttle,
    RESERVATION_TTL_DEFAULT_S,
};
use work::{skip_busy, Busy, Flight, Workers};

const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
const TERM_GRACE: Duration = Duration::from_secs(2);

/// Host operations beyond the resource-control methods shared in `Platform`.
/// The executable supplies this adapter at its platform boundary.
pub trait Backend: Send + Sync + 'static {
    fn platform(&self) -> &dyn Platform;
    fn create_worktree(&self, repo: &Path, id: &AgentId, copy: &[String]) -> Result<PathBuf>;
    fn verify_worktree(
        &self,
        repo: &Path,
        id: &AgentId,
        path: &Path,
        setup_required: bool,
    ) -> Result<()> {
        Ok(vivarium_sys::worktree::verify_persisted(
            repo,
            id,
            path,
            setup_required,
        )?)
    }
    /// Persist the checked ownership record before releasing the workload.
    fn launch(
        &self,
        spec: &Launch<'_>,
        persist: impl FnOnce(&OwnershipRecord) -> Result<()>,
    ) -> Result<OwnershipRecord>;
    fn verify(&self, record: &OwnershipRecord) -> Result<()>;
    fn prepare_build(
        &self,
        record: &OwnershipRecord,
        _launcher: u32,
    ) -> Result<Option<BuildCgroup>> {
        self.verify(record)?;
        Ok(None)
    }
    fn build_usage(&self, _build: &BuildCgroup) -> Result<BuildUsage> {
        bail!("build cgroup tracking is unavailable")
    }
    fn remove_build(&self, _build: &BuildCgroup) -> Result<bool> {
        bail!("build cgroup tracking is unavailable")
    }
    fn register(&self, record: &OwnershipRecord) -> Result<()>;
    fn exited(&self, record: &OwnershipRecord) -> Result<bool>;
    fn exit_code(&self, _record: &OwnershipRecord) -> Metric<i32> {
        Metric::Unavailable
    }
    fn snapshot(
        &self,
        record: &OwnershipRecord,
        copy: &[String],
        registration: &dyn CheckpointRegistration,
    ) -> Result<u64> {
        Ok(worktree::snapshot_registered(
            &record.worktree,
            &record.agent,
            copy,
            registration,
        )?)
    }
    fn reconcile_checkpoints(
        &self,
        worktree: &Path,
        id: &AgentId,
        reconcile: impl FnOnce(&BTreeMap<u64, String>) -> Result<()>,
    ) -> Result<()> {
        worktree::reconcile_checkpoints(worktree, id, |refs| {
            reconcile(refs).map_err(|err| vivarium_core::PlatformError::Other(err.to_string()))
        })?;
        Ok(())
    }
    fn restore(
        &self,
        worktree: &Path,
        id: &AgentId,
        cp: u64,
        copy: &[String],
        registration: &dyn CheckpointRegistration,
        mut journal: impl FnMut(RestoreUpdate<'_>) -> Result<()>,
    ) -> Result<RestoreOutcome> {
        Ok(worktree::restore_registered(
            worktree,
            id,
            cp,
            copy,
            registration,
            |update| {
                journal(update).map_err(|err| vivarium_core::PlatformError::Other(err.to_string()))
            },
        )?)
    }
    fn recover_restore(
        &self,
        worktree: &Path,
        id: &AgentId,
        cp: u64,
        plan: &RestorePlan,
        checkout_ready: impl FnOnce(&RestoreOutcome) -> Result<()>,
    ) -> Result<RestoreOutcome> {
        Ok(worktree::recover_restore(
            worktree,
            id,
            cp,
            plan,
            |result| {
                checkout_ready(result)
                    .map_err(|err| vivarium_core::PlatformError::Other(err.to_string()))
            },
        )?)
    }
    fn swap_room(&self, _record: &OwnershipRecord) -> Metric<u64> {
        Metric::Unavailable
    }
    fn clear_cpu_max(&self, _record: &OwnershipRecord) -> Result<()> {
        bail!("resetting the CPU quota is not supported")
    }
    fn set_io_weight(&self, _record: &OwnershipRecord, _value: Option<u32>) -> Result<()> {
        bail!("setting I/O weight is not supported")
    }
    /// Current usage for admission accounting. Read-only and safe to omit if
    /// the identity or accounting scope cannot be established cheaply.
    fn admission_usage(&self, record: &OwnershipRecord) -> Metric<u64> {
        self.verify(record)
            .ok()
            .and_then(|()| self.platform().usage(&record.agent).ok())
            .map_or(Metric::Unavailable, |usage| {
                Metric::Value(usage.memory_current)
            })
    }
    fn capture_pane(&self, _record: &OwnershipRecord) -> Result<String> {
        bail!("cannot read terminal output")
    }
    fn attach(&self, record: &OwnershipRecord, term: &str) -> Command;
    /// Standalone placement probe for `vivarium exec` (ARCH §2.1/§2.6):
    /// the frozen diagnostic code refusing this caller, if any. The
    /// default is the real Linux probe; test backends override it.
    fn exec_refusal(&self, pid: u32, program: &str) -> Option<&'static str> {
        vivarium_sys::cgroup::standalone_refusal_code(pid, program)
    }
    /// Positive-evidence end check for an InPlaceExec workload: the
    /// recorded main process is gone/mismatched AND its cgroup is gone
    /// or empty. The default reads /proc + cgroupfs; tests override.
    /// Program exec'd (through the scope) as the DaemonSpawn
    /// supervisor; must dispatch `--vivarium-supervise`.
    fn supervisor_program(&self) -> std::path::PathBuf {
        std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("vivarium"))
    }
    fn exec_workload_ended(
        &self,
        root_pid: Option<u32>,
        root_start_ticks: Option<u64>,
        boot_id: Option<&str>,
        cgroup: Option<&str>,
    ) -> bool {
        exec_ended_default(root_pid, root_start_ticks, boot_id, cgroup)
    }
}

/// Positive-evidence end check (F9/D7): release only on genuinely
/// empty/absent scope cgroup with the recorded pid gone/mismatched;
/// unreadable populated evidence keeps holding.
fn exec_ended_default(
    root_pid: Option<u32>,
    root_start_ticks: Option<u64>,
    boot_id: Option<&str>,
    cgroup: Option<&str>,
) -> bool {
    use vivarium_sys::cgroup::PopulatedState;
    let cgroup_ended = |group: Option<&str>| match group {
        Some(group) => matches!(
            vivarium_sys::cgroup::populated_state_of(group),
            PopulatedState::Empty | PopulatedState::Absent
        ),
        None => true,
    };
    let Some(pid) = root_pid else {
        return cgroup_ended(cgroup);
    };
    let boot_now = vivarium_sys::ownership::boot_id().unwrap_or_default();
    if boot_id.is_some_and(|boot| boot != boot_now) {
        return true;
    }
    let alive = vivarium_sys::procfs::evidence(pid)
        .ok()
        .flatten()
        .is_some_and(|evidence| Some(evidence.process.start_ticks) == root_start_ticks);
    if alive {
        return false;
    }
    cgroup_ended(cgroup)
}

pub struct Launch<'a> {
    pub id: &'a AgentId,
    pub worktree: &'a Path,
    pub argv: &'a [String],
    pub shim_dir: &'a Path,
    pub limits: &'a Limits,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentView {
    pub id: AgentId,
    pub agent: String,
    pub state: AgentState,
    pub priority: Priority,
    #[serde(default)]
    pub memory_reserve_bytes: u64,
    #[serde(default)]
    pub memory_max_bytes: u64,
    #[serde(default)]
    pub cpu_weight: Option<u32>,
    #[serde(default)]
    pub cpu_max: Option<(u64, u64)>,
    #[serde(default)]
    pub resource_sources: ResourceSources,
    pub memory_mb: Metric<u64>,
    pub memory_peak_mb: Metric<u64>,
    pub cpu_percent: Metric<f64>,
    pub processes: Metric<u64>,
    pub pressure: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<SampleOutcome>,
    pub reason: Option<String>,
    pub gate_position: Option<usize>,
    #[serde(default)]
    pub lingering_build_count: usize,
    #[serde(default)]
    pub lingering_build_memory_mb: Option<u64>,
}

pub struct Daemon<B> {
    backend: B,
    paths: Paths,
}

/// Run the scheduler body catching panics: returns true when it
/// panicked (B6: the caller exits the process instead of leaving
/// a half-dead daemon that accepts but never schedules).
fn scheduler_panicked<F: FnOnce()>(work: F) -> bool {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).is_err()
}

impl<B: Backend> Daemon<B> {
    pub fn new(backend: B, paths: Paths) -> Self {
        Self { backend, paths }
    }

    pub fn serve(self) -> Result<()> {
        self.paths.prepare()?;
        let socket = Socket::bind(&self.paths.socket, &self.paths.runtime.join("daemon.lock"))?;
        let (sender, messages) = crate::rpc::scheduler_channel(128);
        let mut engine = Engine::new(self.backend, self.paths)?;
        let worker = std::thread::Builder::new()
            .name("vivarium-scheduler".into())
            .spawn(move || {
                // B6: a scheduler panic must not leave a half-dead
                // daemon accepting connections that can never run.
                if scheduler_panicked(|| engine.schedule(messages)) {
                    eprintln!("vivarium: scheduler thread panicked; exiting");
                    std::process::exit(1);
                }
            })?;
        let result = socket.serve(sender);
        // Always join: scheduler exit (panic handled above, or the
        // channel closing) is fatal to serve(), never silent.
        let joined = worker.join();
        if joined.is_err() {
            anyhow::bail!("scheduler has stopped");
        }
        match result {
            Ok(()) => Ok(()),
            Err(err) => Err(err),
        }
    }
}

struct LiveMetrics {
    sample: CgroupUsage,
    at: Instant,
    cpu_percent: Metric<f64>,
    events: Option<MemoryEvents>,
}

struct Engine<B> {
    backend: Arc<B>,
    workers: Workers<B>,
    flights: HashMap<AgentId, Flight>,
    generations: HashMap<AgentId, u64>,
    orphaned_starts: HashMap<AgentId, u8>,
    monitor_cursor: Option<AgentId>,
    deferred_stops: HashMap<AgentId, Vec<work::Responder>>,
    deferred_control: BTreeMap<u64, work::Task<B>>,
    detached_evictions: HashMap<AgentId, u64>,
    pending_history: VecDeque<work::HistoryRecord>,
    pending_history_ids: HashSet<String>,
    history_failures: u64,
    checkpoint_holds: HashSet<AgentId>,
    restore_retries: BTreeMap<AgentId, Duration>,
    allow_eviction_without_checkpoint: bool,
    memory_critical: bool,
    shims_dirty: bool,
    shims_cleanup_active: bool,
    paths: Paths,
    store: Store,
    agents: BTreeMap<AgentId, Agent>,
    admission: Admission,
    gate: BuildGate,
    tickets: HashMap<u64, gating::Ticket>,
    builds: BTreeMap<PathBuf, crate::store::Build>,
    build_cleanups: HashSet<PathBuf>,
    build_cleanup_retries: HashMap<PathBuf, work::RetryState>,
    docker: crate::docker::Tracker,
    pressure: PressureController,
    pressure_label: Option<String>,
    cpu_weight: Option<u32>,
    cpu_max: Option<(u64, u64)>,
    io_weight: Option<u32>,
    metrics: HashMap<AgentId, LiveMetrics>,
    observations: HashMap<AgentId, detect::Observation>,
    monitored: HashMap<AgentId, enforce::Monitored>,
    control_status: BTreeMap<AgentId, enforce::ControlStatus>,
    enforcement_events: HashMap<enforce::FailureKey, (i64, u64)>,
    stop_retry: HashMap<AgentId, (Duration, Duration)>,
    memory_blocked: Arc<std::sync::atomic::AtomicBool>,
    start: Instant,
    caps: Capabilities,
    logged_cgroup_fallback: bool,
    tools_available: [bool; 2],
    last_slow_step: Option<Duration>,
    /// Live DaemonSpawn workers by worker_id (reservation id).
    /// Slice fixed at daemon startup (M-10 single source).
    startup_slice: String,
    slice_drift_logged: bool,
    last_prune_at: i64,
    spawns: HashMap<String, spawn::SpawnWorker>,
    /// RPC client id -> attached spawn worker_id.
    spawn_attachments: HashMap<u64, String>,
}

pub(crate) fn timestamp() -> String {
    Local::now().to_rfc3339_opts(SecondsFormat::Secs, false)
}

fn job(agent: &Agent, delegated_memory: bool) -> Job {
    Job {
        id: agent.id.clone(),
        priority: agent.priority,
        expected_peak_bytes: Some(agent_reserve(agent, delegated_memory)),
    }
}

fn agent_reserve(agent: &Agent, delegated_memory: bool) -> u64 {
    admission_reserve(
        agent.uncapped_estimate.unwrap_or(agent.estimate),
        agent.memory_max,
        agent.resource_sources,
        cap_is_enforceable(agent, delegated_memory),
    )
}

fn cap_is_enforceable(agent: &Agent, delegated_memory: bool) -> bool {
    if agent.ownership.is_some() {
        // A fallback process can still have a cgroup path. Older rows with
        // no launch receipt cannot establish that the hard cap was applied.
        agent.launch.as_ref().is_some_and(|launch| launch.scoped)
    } else {
        delegated_memory
    }
}

fn automatic_reserve(sources: ResourceSources) -> bool {
    matches!(
        sources.memory_reserve,
        ResourceSource::Auto | ResourceSource::History | ResourceSource::Default
    )
}

fn manual_memory_max(sources: ResourceSources) -> bool {
    matches!(
        sources.memory_max,
        ResourceSource::Cli | ResourceSource::Repo | ResourceSource::Global
    )
}

fn admission_reserve(
    estimate: u64,
    memory_max: u64,
    sources: ResourceSources,
    delegated_memory: bool,
) -> u64 {
    if delegated_memory && automatic_reserve(sources) && manual_memory_max(sources) {
        estimate.min(memory_max)
    } else {
        estimate
    }
}

fn has_capacity_reason(agent: &Agent) -> bool {
    agent
        .reason
        .as_deref()
        .is_some_and(|reason| reason.starts_with(Reason::ReservationExceedsCapacity.as_str()))
}

/// History-quantile estimator shared by run/exec/spawn (D96).
fn estimate_from_store(
    store: &crate::store::Store,
    signature: &CommandSignature,
    config: AdmissionConfig,
) -> Result<u64> {
    let peaks: Vec<_> = store
        .samples(&signature_string(signature)?)?
        .into_iter()
        .map(|sample| sample.peak_bytes)
        .collect();
    Ok(config.estimate_bytes(quantile(&peaks, config.estimate_quantile)))
}

fn signature_string(signature: &CommandSignature) -> Result<String> {
    Ok(serde_json::to_string(&(&signature.repo, &signature.argv))?)
}

fn agent_signatures(repo: &Path, agent: &str, provider: &AgentConfig) -> Result<(String, String)> {
    // Generated hook arguments contain a session ID. Only the configured argv
    // identifies a command for history.
    let command = CommandSignature::new(repo, std::slice::from_ref(&provider.cmd));
    let signature = serde_json::to_string(&(&command.repo, agent, &command.argv))?;
    Ok((signature, signature_string(&command)?))
}

fn prefer_cli<T>(cli: Option<T>, config: Option<T>, source: &mut ResourceSource) -> Option<T> {
    if cli.is_some() {
        *source = ResourceSource::Cli;
        cli
    } else {
        config
    }
}

fn cpu_quota(cores: f64, available: usize) -> Result<(u64, u64)> {
    anyhow::ensure!(
        cores.is_finite() && cores > 0.0,
        "CPU max must be greater than zero"
    );
    anyhow::ensure!(
        cores <= available as f64,
        "CPU max exceeds the {available} available CPU cores"
    );
    // Linux requires both quota and period to be at least 1 ms and
    // the period to be at most 1 s. Use a slower period for small quotas.
    let period = (1000.0 / cores).ceil().max(100_000.0);
    anyhow::ensure!(
        period <= 1_000_000.0,
        "CPU max is below the cgroup minimum of 0.001 cores"
    );
    Ok(((cores * period).floor().max(1000.0) as u64, period as u64))
}

fn parse<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params).map_err(|_| RpcError::invalid())
}

/// One-line remedy text for an exec placement refusal (ARCH §2.6:
/// stderr is `vivarium: refused: <code>: <detail>`).
fn exec_refusal_detail(code: &str) -> &'static str {
    match code {
        "cgroup_v1" => "a unified cgroup v2 hierarchy is required",
        "windows_binary" => "Windows executables cannot run under cgroup control; use the Linux build",
        "no_systemd_user" => "no systemd user manager found; log in or enable lingering first",
        "parent_limit_escape" => {
            "the caller sits under a finite ancestor limit; run through the harness nested placement instead"
        }
        "domain_metrics_unavailable" => {
            "admission domain metrics are unavailable; retry once measurement recovers"
        }
        _ => "placement refused",
    }
}

fn reservation_rpc(error: ReservationError) -> RpcError {
    match &error {
        ReservationError::LeaseMismatch(_) => RpcError::new(
            RpcErrorCode::Lease.code(),
            "lease token mismatch for exec reservation",
        ),
        ReservationError::IdempotencyConflict(key) => RpcError::new(
            RpcErrorCode::IdempotencyConflict.code(),
            format!("idempotency key reused with different parameters: {key}"),
        ),
        _ => RpcError::domain(error.to_string()),
    }
}

fn random_hex(bytes: usize) -> Result<String> {
    let mut buffer = vec![0u8; bytes];
    getrandom::getrandom(&mut buffer).map_err(|_| anyhow!("cannot generate random bytes"))?;
    Ok(buffer.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn exec_params_hash(agent: &str, worktree: &Path, pid: u32, reserve: u64) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in format!("{agent}:{}:{pid}:{reserve}", worktree.display()).bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

#[allow(clippy::too_many_arguments)]
fn exec_prepare_reply(
    agent_id: &str,
    reservation_id: &str,
    generation: i64,
    reserved_bytes: u64,
    owner_nonce: String,
    lease_token: String,
    adapter: &str,
    io_mode: String,
    cgroup: String,
    slice: &str,
) -> Value {
    let agent = AgentId(agent_id.to_string());
    json!({
        "agent_id": agent_id,
        "reservation_id": reservation_id,
        "generation": generation,
        "reserved_bytes": reserved_bytes,
        "owner_nonce": owner_nonce,
        "lease_token": lease_token,
        "unit": vivarium_sys::tmux::unit(&agent),
        "slice": slice,
        "cgroup": cgroup,
        "adapter": adapter,
        "io_mode": io_mode,
        "placement": Placement::Standalone.as_str(),
        "launch": LaunchKindModel::InPlaceExec.as_str(),
    })
}

/// InPlace identity check (ARCH §3): pid + start ticks + boot id must
/// match the recorded row and `VIVARIUM_OWNER_NONCE` in the workload
/// environment must equal the DB nonce.
fn exec_identity_matches(fields: &crate::store::OwnershipFields) -> bool {
    let Some(pid) = fields.root_pid.and_then(|pid| u32::try_from(pid).ok()) else {
        return false;
    };
    let Ok(Some(evidence)) = vivarium_sys::procfs::evidence(pid) else {
        return false;
    };
    if Some(evidence.process.start_ticks) != fields.root_start_ticks.map(|ticks| ticks as u64) {
        return false;
    }
    if fields
        .boot_id
        .as_deref()
        .is_some_and(|boot| vivarium_sys::ownership::boot_id().ok().as_deref() != Some(boot))
    {
        return false;
    }
    let Some(nonce) = fields.owner_nonce.as_deref() else {
        return false;
    };
    let Ok(environ) = std::fs::read(format!("/proc/{pid}/environ")) else {
        return false;
    };
    environ
        .split(|byte| *byte == 0)
        .any(|entry| entry == format!("VIVARIUM_OWNER_NONCE={nonce}").as_bytes())
}

#[derive(Deserialize)]
struct ById {
    id: AgentId,
}

#[derive(Default, Deserialize)]
struct Run {
    agent: String,
    request_id: Option<String>,
    repo: PathBuf,
    priority: Option<Priority>,
    memory_reserve_bytes: Option<u64>,
    memory_max_bytes: Option<u64>,
    cpu_weight: Option<u32>,
    cpu_max: Option<f64>,
}

#[derive(Deserialize)]
struct Resume {
    id: AgentId,
    request_id: Option<String>,
}

#[derive(Deserialize)]
struct Restore {
    id: AgentId,
    cp: u64,
    request_id: Option<String>,
}

#[derive(Deserialize)]
struct Attach {
    id: AgentId,
    tty: PathBuf,
    term: String,
}

#[derive(Deserialize)]
struct Hook {
    id: AgentId,
    kind: String,
}

/// `vivarium exec` admission request (Standalone × InPlaceExec slice).
/// `pid` is the wrapper process that will exec in place; `program` is
/// the workload argv[0] as text (placement probing only).
#[derive(Deserialize)]
struct ExecPrepare {
    agent: String,
    worktree: PathBuf,
    pid: u32,
    program: String,
    io_mode: String,
    idempotency_key: String,
    /// Client-held lease token (M-9): digest-verified on replay;
    /// generated by the daemon and returned once when absent.
    #[serde(default)]
    lease_token: Option<String>,
}

#[derive(Default, Deserialize)]
struct Follow {
    #[serde(default)]
    after: i64,
}

pub(super) struct PreparedExec {
    config: Config,
    reserve: u64,
    sample: vivarium_core::admission::AdmissionSample,
    evidence_ticks: u64,
    boot_id: String,
    signature: String,
}

/// Lifecycle-lane preparation for exec.prepare (B5): all I/O
/// (placement probe, config load, admission sample, /proc reads)
/// happens here off the scheduler thread.
fn prepare_exec<B: Backend>(
    backend: &B,
    config_path: &Path,
    state_path: &Path,
    request: &ExecPrepare,
) -> Result<PreparedExec, RpcError> {
    if let Some(code) = backend.exec_refusal(request.pid, &request.program) {
        return Err(RpcError::with_data(
            RpcErrorCode::PlacementRefused.code(),
            format!("{code}: {}", exec_refusal_detail(code)),
            json!({"code": code}),
        ));
    }
    let config = load_config(config_path, Some(&request.worktree)).map_err(public_error)?;
    // D96: same estimator path as `run` — manual reserve wins,
    // otherwise the history quantile for this command signature.
    let signature = vivarium_core::history::CommandSignature::new(
        &request.worktree,
        std::slice::from_ref(&request.program),
    );
    let signature_string = signature_string(&signature).map_err(public_error)?;
    let reserve = match config
        .agents
        .get(&request.agent)
        .and_then(|provider| provider.memory_reserve_mb)
    {
        Some(mb) => mb * MIB,
        None => {
            let store = crate::store::Store::connect(&state_path.join("vivarium.sqlite3"))
                .map_err(public_error)?;
            estimate_from_store(&store, &signature, config.admission).map_err(public_error)?
        }
    };
    let reserve = config.admission.floor_bytes(reserve).max(MIB);
    let sample = enforce::build_admission_sample(backend.platform());
    let memory = vivarium_core::admission::Admission::new(config.admission)
        .check_memory(&sample, Some(reserve));
    if memory.exceeds_capacity(reserve) {
        return Err(RpcError::with_data(
            RpcErrorCode::Capacity.code(),
            format!("capacity: {}", memory.capacity_diagnostic()),
            json!({"code": "capacity"}),
        ));
    }
    let evidence = vivarium_sys::procfs::evidence(request.pid)
        .ok()
        .flatten()
        .filter(|evidence| evidence.process.pid == request.pid)
        .ok_or_else(|| RpcError::domain("caller process vanished before exec"))?;
    let boot_id = vivarium_sys::ownership::boot_id().map_err(|err| public_error(err.into()))?;
    Ok(PreparedExec {
        config,
        reserve,
        sample,
        evidence_ticks: evidence.process.start_ticks,
        boot_id,
        signature: signature_string,
    })
}

impl<B: Backend> Engine<B> {
    fn new(backend: B, paths: Paths) -> Result<Self> {
        let config = load_config(&paths.config, None)?;
        let mut store = Store::open(&paths.state.join("vivarium.sqlite3"))?;
        let mut admission = Admission::new(config.admission);
        admission.set_aging_s(config.scheduler.aging_s);
        let docker = crate::docker::Tracker::recover(&mut store, &mut admission)?;
        let cores = backend.platform().cpu_cores();
        let backend = Arc::new(backend);
        let mut engine = Self {
            workers: Workers::new(backend.clone(), config.scheduler.workers)?,
            flights: HashMap::new(),
            generations: HashMap::new(),
            orphaned_starts: HashMap::new(),
            monitor_cursor: None,
            deferred_stops: HashMap::new(),
            deferred_control: BTreeMap::new(),
            detached_evictions: HashMap::new(),
            pending_history: VecDeque::new(),
            pending_history_ids: HashSet::new(),
            history_failures: 0,
            checkpoint_holds: HashSet::new(),
            restore_retries: BTreeMap::new(),
            allow_eviction_without_checkpoint: config.allow_eviction_without_checkpoint,
            memory_critical: false,
            shims_dirty: true,
            shims_cleanup_active: false,
            caps: backend.platform().capabilities(),
            logged_cgroup_fallback: false,
            tools_available: [executable("tmux".as_ref()), executable("git".as_ref())],
            last_slow_step: None,
            backend,
            paths,
            store,
            admission,
            docker,
            gate: BuildGate::new(&config.gate.build, cores),
            pressure: PressureController::new(&config, cores),
            agents: BTreeMap::new(),
            tickets: HashMap::new(),
            builds: BTreeMap::new(),
            build_cleanups: HashSet::new(),
            build_cleanup_retries: HashMap::new(),
            metrics: HashMap::new(),
            observations: HashMap::new(),
            monitored: HashMap::new(),
            control_status: BTreeMap::new(),
            enforcement_events: HashMap::new(),
            stop_retry: HashMap::new(),
            memory_blocked: Arc::default(),
            startup_slice: config.slice.clone(),
            slice_drift_logged: false,
            last_prune_at: 0,
            spawns: HashMap::new(),
            spawn_attachments: HashMap::new(),
            pressure_label: None,
            cpu_weight: None,
            cpu_max: None,
            io_weight: None,
            start: Instant::now(),
        };
        engine.recover_builds()?;
        engine.recover(&config)?;
        engine.recover_spawns()?;
        engine.reload_pending_history(Duration::ZERO);
        Ok(engine)
    }

    fn recover(&mut self, config: &Config) -> Result<()> {
        // Seed reservations before considering any queued jobs.
        let mut agents = self.store.agents()?;
        for agent in &mut agents {
            // A legacy capped row can hold only the effective reservation.
            let mut changed = false;
            if !cap_is_enforceable(agent, self.caps.delegated_memory)
                && agent.uncapped_estimate.is_none()
                && automatic_reserve(agent.resource_sources)
                && (manual_memory_max(agent.resource_sources)
                    || (agent.resource_sources.memory_max == ResourceSource::Auto
                        && agent.estimate == agent.memory_max))
            {
                agent.uncapped_estimate = Some(self.legacy_uncapped_estimate(agent, config)?);
                changed = true;
            }
            let estimate = agent_reserve(agent, self.caps.delegated_memory);
            if changed || estimate != agent.estimate {
                agent.estimate = estimate;
                self.store.save(agent, None)?;
            }
            // Older rows recorded one throttle cause in the display reason.
            if agent.state == AgentState::Throttled && agent.throttle.reason().is_none() {
                agent.throttle = Throttle::from_reason(agent.reason.as_deref());
            }
            if agent.ownership.is_some() {
                self.admission
                    .recover(job(agent, self.caps.delegated_memory), Metric::Unavailable)?;
                if agent.reason.as_deref() == Some("eviction_checkpoint_failed") {
                    self.checkpoint_holds.insert(agent.id.clone());
                }
            }
            self.agents.insert(agent.id.clone(), agent.clone());
        }
        for agent in &agents {
            if let Some(path) = &agent.worktree {
                let result = self
                    .backend
                    .verify_worktree(&agent.repo, &agent.id, path, agent.worktree_setup_required)
                    .and_then(|()| {
                        self.backend.reconcile_checkpoints(path, &agent.id, |refs| {
                            self.store.reconcile_checkpoints(&agent.id, refs)
                        })
                    });
                if let Err(err) = result {
                    eprintln!(
                        "vivarium: cannot reconcile checkpoints for {}: {err}",
                        agent.id
                    );
                }
            }
        }
        for agent in agents.iter().filter(|agent| agent.ownership.is_some()) {
            if agent.stop_intent.is_some() {
                self.queue_stop(agent.clone(), &mut Vec::new())?;
            } else if self
                .backend
                .platform()
                .never_started(agent.ownership.as_ref().expect("ownership checked"))
            {
                // The previous daemon died after persisting ownership but
                // before writing the pane GO marker, so no workload ever
                // spawned and the launch spec is gone. Ending the agent
                // through the normal stop path reaps the gated pane and
                // releases its reservation instead of recovering it as a
                // Running agent with no workload.
                let mut stopping = agent.clone();
                stopping.stop_intent = Some(StopIntent {
                    state: AgentState::Error,
                    reason: "launch_never_started".into(),
                    checkpoint: None,
                    started: false,
                });
                self.put(stopping.clone(), None)?;
                self.queue_stop(stopping, &mut Vec::new())?;
            } else {
                self.start_monitor(agent.clone()).or_else(skip_busy)?;
            }
        }
        for mut agent in agents.into_iter().filter(|a| a.ownership.is_none()) {
            if agent.state == AgentState::Evicted && agent.pending_restart.is_none() {
                // Rows from before W-4 carry no eviction work-file
                // context; record it as unknown rather than guessing.
                agent.pending_restart = Some(PendingRestart {
                    work_files: WorkFileStatus::Unknown,
                });
                self.put(agent.clone(), None)?;
            }
            if let Some(pending) = self.store.pending_restore(&agent.id)? {
                if let Err(err) = self.recover_restore(&agent, pending.target, &pending.plan) {
                    eprintln!("vivarium: cannot finish restore for {}: {err:#}", agent.id);
                    self.defer_restore(&agent.id);
                    continue;
                }
                agent = self.get(&agent.id)?;
            }
            if agent.state == AgentState::Starting {
                if agent.stop_intent.is_some() {
                    self.complete_stop(agent)?;
                    continue;
                }
                self.change(
                    agent.clone(),
                    AgentState::Queued,
                    "launch_interrupted",
                    None,
                )?;
                agent.state = AgentState::Queued;
            }
            if agent.state.treatment().requires_admission {
                self.admission.submit(
                    job(&agent, self.caps.delegated_memory),
                    AdmissionSample::UNAVAILABLE,
                )?;
            }
        }
        // Re-register live InPlaceExec reservations with admission
        // accounting (F4: exactly once, in the Admission ledger —
        // recover_reservations skips exec-* so nothing double-counts;
        // tick reconciliation finishes the ledger entry on end
        // evidence). Queued rows get a fresh ticket on replay.
        for fields in self.store.in_place_ownerships()? {
            let reservation_id = format!("exec-{}", fields.agent.0);
            if let Some(record) = self.store.reservation(&reservation_id)? {
                match record.state {
                    vivarium_core::runtime_model::ReservationState::Reserved
                    | vivarium_core::runtime_model::ReservationState::Starting
                    | vivarium_core::runtime_model::ReservationState::Active => {
                        let _ = self.admission.recover(
                            Job {
                                id: fields.agent.clone(),
                                priority: vivarium_core::Priority::Interactive,
                                expected_peak_bytes: Some(record.reserved_bytes),
                            },
                            Metric::Unavailable,
                        );
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn recover_restore(&mut self, agent: &Agent, cp: u64, plan: &RestorePlan) -> Result<()> {
        let path = agent.worktree.as_deref().context("no worktree")?;
        self.backend.verify_worktree(
            &agent.repo,
            &agent.id,
            path,
            agent.worktree_setup_required,
        )?;
        let result = self
            .backend
            .recover_restore(path, &agent.id, cp, plan, |result| {
                self.store.record_restore_checkout(&agent.id, result)
            })?;
        self.record_restore(agent.clone(), &result)
    }

    fn record_restore(&mut self, agent: Agent, result: &RestoreOutcome) -> Result<()> {
        let state = agent.state;
        self.change_with_history(
            agent,
            state,
            "checkpoint_restored",
            Some(result.saved),
            None,
            Some(result),
        )
    }

    #[cfg(test)]
    fn handle(&mut self, client: u64, method: &str, params: Value) -> Result<Reply, RpcError> {
        self.handle_with_fds(client, method, params, Vec::new(), None)
    }

    fn handle_with_fds(
        &mut self,
        client: u64,
        method: &str,
        params: Value,
        fds: Vec<std::os::fd::OwnedFd>,
        peer_pid: Option<u32>,
    ) -> Result<Reply, RpcError> {
        let value = match method {
            "ls" | "top" => {
                let mut views: Vec<AgentView> =
                    self.agents.values().map(|agent| self.view(agent)).collect();
                views.extend(self.exec_views());
                json!(views)
            }
            "events.follow" => {
                let Follow { after } = parse(params)?;
                return Ok(Reply::Follow(after.max(0)));
            }
            "exec.prepare" => {
                let prepared =
                    parse(params).and_then(|request| self.exec_prepare(peer_pid, request))?;
                return Ok(Reply::Value(prepared));
            }
            "worker.start" => {
                return self.worker_start(client, params, fds, peer_pid);
            }
            "worker.signal" => {
                let done = parse(params).and_then(|request| self.worker_signal(request))?;
                return Ok(Reply::Value(done));
            }
            "worker.status" => {
                let status = parse(params).and_then(|request| self.worker_status(request))?;
                return Ok(Reply::Value(status));
            }
            "worker.attach_client" => {
                return self.worker_attach_client(client, params, fds);
            }
            "gate.started" => {
                self.start_build(client, parse(params)?)
                    .map_err(public_error)?;
                json!({"ok":true})
            }
            "gate.finish" => {
                self.finish_gate(client, parse(params)?)
                    .map_err(public_error)?;
                json!({"ok":true})
            }
            "doctor" => {
                let sample = self.sample_admission_memory();
                let admission = self.admission.check_memory(&sample, None).into_bounds();
                json!({
                    "platform": self.caps,
                    "docker_unreachable": self.docker.unreachable_endpoints(),
                    "degraded_agents": self.control_status.iter()
                        .filter(|(_, status)| **status == enforce::ControlStatus::Degraded)
                        .map(|(id, _)| id).collect::<Vec<_>>(),
                    "tmux": self.tools_available[0],
                    "git": self.tools_available[1],
                    "control": if self.caps.delegated_memory { "cgroup-v2" } else { "process-group" },
                    "admission": admission,
                })
            }
            _ => return Err(RpcError::new(-32601, "Method not found")),
        };
        Ok(Reply::Value(value))
    }

    /// Admission + reservation claim for `vivarium exec`
    /// (Standalone x InPlaceExec, ARCH \u00a72.4/\u00a74, A-4; F1/F3 unified):
    /// probe placement, hard-capacity fail-closed, then the SAME
    /// submit->decide path as `run`. When the job does not fit the
    /// reservation stays Queued and the reply says `queued`; the
    /// CLI re-sends with the same idempotency key (promotion chosen:
    /// replay re-evaluates through decide/recheck). Spawn/exec
    /// happens only after Admitted, with the ledger entry inserted
    /// by decide() before any process starts. Terminal replays
    /// return the terminal outcome, never a go-ahead (F2).
    fn exec_prepare(
        &mut self,
        peer_pid: Option<u32>,
        request: ExecPrepare,
    ) -> Result<Value, RpcError> {
        let prepared = prepare_exec(
            &*self.backend,
            &self.paths.config,
            &self.paths.state,
            &request,
        )?;
        self.exec_prepare_finish(peer_pid, request, prepared)
    }

    /// Scheduler-thread tail of exec.prepare (B5): claim + record
    /// only; all I/O happened in prepare_exec on a Lifecycle worker
    /// (or inline for direct/internal calls).
    fn exec_prepare_finish(
        &mut self,
        peer_pid: Option<u32>,
        request: ExecPrepare,
        prepared: PreparedExec,
    ) -> Result<Value, RpcError> {
        let PreparedExec {
            config,
            reserve,
            mut sample,
            evidence_ticks,
            boot_id,
            signature,
        } = prepared;
        if request.idempotency_key.is_empty() || request.idempotency_key.len() > 128 {
            return Err(RpcError::invalid());
        }
        let io_mode = match request.io_mode.as_str() {
            "tty" => IoMode::Tty,
            "stdio" => IoMode::Stdio,
            _ => return Err(RpcError::invalid()),
        };
        ExecutionMode::new(Placement::Standalone, LaunchKindModel::InPlaceExec, io_mode)
            .map_err(|_| RpcError::invalid())?;
        // B2: bind the asserted pid to the socket peer when known.
        if let Some(peer) = peer_pid {
            if peer != request.pid {
                return Err(RpcError::invalid());
            }
        }
        let adapter = adapter_id_for(&request.agent);
        let now = chrono::Utc::now().timestamp();
        if config.slice != self.startup_slice && !self.slice_drift_logged {
            eprintln!(
                "vivarium: global slice changed to {} while daemon runs with {}; restart the daemon to apply",
                config.slice, self.startup_slice
            );
            self.slice_drift_logged = true;
        }
        sample.memory_psi = if self.admission.uses_memory_psi() {
            self.psi(vivarium_core::PsiResource::Memory)
        } else {
            vivarium_core::Metric::Unavailable
        };
        let presented = request
            .lease_token
            .clone()
            .filter(|token| !token.is_empty());
        if let Some(token) = &presented {
            if !(16..=128).contains(&token.len()) {
                return Err(RpcError::invalid());
            }
        }
        // B3: dedup by workload identity before creating anything.
        if let Some(fields) = self
            .store
            .in_place_by_identity(request.pid, evidence_ticks, &boot_id)
            .map_err(public_error)?
        {
            let reservation_id = format!("exec-{}", fields.agent.0);
            if let Some(record) = self
                .store
                .reservation(&reservation_id)
                .map_err(reservation_rpc)?
            {
                if record.state.is_terminal() {
                    return Err(RpcError::domain(format!(
                        "exec reservation already {}",
                        record.state.as_str()
                    )));
                }
                let holder = presented.as_ref().is_some_and(|token| {
                    record.lease_token_hash.as_deref()
                        == Some(crate::store::hash_lease_token(token).as_str())
                });
                let holder_token = if holder { presented.clone() } else { None };
                return self.exec_promote_or_reply(
                    fields,
                    &record,
                    holder_token,
                    &adapter,
                    &request,
                    reserve,
                    sample,
                    now,
                );
            }
        }
        // Create (or idempotency-replay) the Queued reservation.
        let (token_plain, fresh) = match &presented {
            Some(token) => (token.clone(), false),
            None => (random_hex(16).map_err(public_error)?, true),
        };
        let params_hash = exec_params_hash(&request.agent, &request.worktree, request.pid, reserve);
        let candidate = random_hex(6).map_err(public_error)?;
        let created = self
            .store
            .create_reservation(
                NewReservation {
                    id: Some(format!("exec-{candidate}")),
                    reserved_bytes: reserve,
                    ttl_s: Some(RESERVATION_TTL_DEFAULT_S),
                    lease_token_hash: Some(token_plain.clone()),
                    idempotency_key: Some(request.idempotency_key.clone()),
                    params_hash: Some(params_hash),
                },
                now,
            )
            .map_err(reservation_rpc)?;
        let current = self
            .store
            .reservation(&created.id)
            .map_err(reservation_rpc)?
            .ok_or_else(|| RpcError::domain("exec reservation vanished"))?;
        if current.state.is_terminal() {
            return Err(RpcError::domain(format!(
                "exec reservation already {}",
                current.state.as_str()
            )));
        }
        let agent_id = current
            .id
            .strip_prefix("exec-")
            .unwrap_or(&candidate)
            .to_owned();
        let agent = AgentId(agent_id.clone());
        let holder = fresh
            || presented.as_ref().is_some_and(|token| {
                current.lease_token_hash.as_deref()
                    == Some(crate::store::hash_lease_token(token).as_str())
            });
        let holder_token = if holder { Some(token_plain) } else { None };
        // Ownership row at create (stable nonce, identity fixed):
        // crash windows after this point are sweep/replay-safe.
        let fields = match self.store.ownership_fields(&agent).map_err(public_error)? {
            Some(fields) => fields,
            None => {
                let owner_nonce = random_hex(32).map_err(public_error)?;
                let unit = vivarium_sys::tmux::unit(&agent);
                let cgroup = format!(
                    "/user.slice/user-{}.slice/{}/{unit}",
                    vivarium_sys::current_uid(),
                    self.startup_slice
                );
                if let Err(err) = self.store.record_in_place_ownership(
                    &agent,
                    current.generation,
                    &owner_nonce,
                    &boot_id,
                    request.pid,
                    evidence_ticks,
                    &cgroup,
                    &request.agent,
                    &signature,
                ) {
                    if let Err(fail_err) = self.store.fail_reservation(
                        &current.id,
                        Some(current.generation),
                        now,
                        Some("cannot record exec ownership".into()),
                    ) {
                        eprintln!("vivarium: cannot fail exec reservation: {fail_err}");
                    }
                    return Err(public_error(err));
                }
                self.store
                    .ownership_fields(&agent)
                    .map_err(public_error)?
                    .ok_or_else(|| RpcError::domain("exec ownership row missing"))?
            }
        };
        self.exec_promote_or_reply(
            fields,
            &current,
            holder_token,
            &adapter,
            &request,
            reserve,
            sample,
            now,
        )
    }

    /// Shared exec promotion/reply tail: Starting/Active replay as
    /// go-ahead; Queued/Reserved re-evaluates through decide
    /// (replay promotion) and claims only when admitted AND the
    /// caller proved lease possession; otherwise replies queued.
    #[allow(clippy::too_many_arguments)]
    fn exec_promote_or_reply(
        &mut self,
        fields: crate::store::OwnershipFields,
        record: &crate::store::ReservationRecord,
        holder_token: Option<String>,
        adapter: &str,
        request: &ExecPrepare,
        reserve: u64,
        sample: vivarium_core::admission::AdmissionSample,
        now: i64,
    ) -> Result<Value, RpcError> {
        use vivarium_core::runtime_model::ReservationState;
        let agent_id = fields.agent.0.clone();
        let go_reply = |this: &Self, record: &crate::store::ReservationRecord| {
            let mut value = exec_prepare_reply(
                &agent_id,
                &record.id,
                fields.generation,
                record.reserved_bytes,
                fields.owner_nonce.clone().unwrap_or_default(),
                holder_token.clone().unwrap_or_default(),
                adapter,
                request.io_mode.clone(),
                fields.cgroup.clone().unwrap_or_default(),
                &this.startup_slice,
            );
            value["state"] = json!("claimed");
            if holder_token.is_none() {
                value.as_object_mut().map(|obj| obj.remove("lease_token"));
            }
            value
        };
        match record.state {
            ReservationState::Starting | ReservationState::Active => Ok(go_reply(self, record)),
            ReservationState::Queued
            | ReservationState::Reserved
            | ReservationState::CapacityLost
            | ReservationState::Requested
            | ReservationState::Evicted
            | ReservationState::Stopping => {
                let Some(token) = holder_token.clone() else {
                    // No lease proof: report queued without promoting
                    // or leaking the token.
                    let mut value = go_reply(self, record);
                    value["state"] = json!("queued");
                    return Ok(value);
                };
                let admitted = if record.state == ReservationState::Reserved {
                    // Admitted+fit before a restart: ledger re-registered
                    // by recover(); claim directly.
                    true
                } else if self.admission.queue_position(&fields.agent).is_some() {
                    self.admission
                        .recheck(&fields.agent, sample)
                        .is_some_and(|decision| decision.admitted())
                } else {
                    self.admission
                        .submit(
                            vivarium_core::admission::Job {
                                id: fields.agent.clone(),
                                priority: vivarium_core::Priority::Interactive,
                                expected_peak_bytes: Some(reserve),
                            },
                            sample,
                        )
                        .map(|decision| decision.admitted())
                        .map_err(|err| RpcError::domain(err.to_string()))?
                };
                if !admitted {
                    let mut value = go_reply(self, record);
                    value["state"] = json!("queued");
                    return Ok(value);
                }
                // Admitted: ledger already counts this reservation.
                let claimed = if record.state == ReservationState::Reserved {
                    self.store
                        .claim_reservation(&record.id, Some(&token), Some(record.generation), now)
                        .map_err(reservation_rpc)
                } else {
                    match self
                        .store
                        .fit_reservation(&record.id, Some(record.generation), now)
                    {
                        Ok(fitted) => self
                            .store
                            .claim_reservation(
                                &record.id,
                                Some(&token),
                                Some(fitted.generation),
                                now,
                            )
                            .map_err(reservation_rpc),
                        Err(err) => Err(reservation_rpc(err)),
                    }
                };
                let claimed = match claimed {
                    Ok(claimed) => claimed,
                    Err(err) => {
                        self.admission.finish(&fields.agent);
                        if let Err(fail_err) = self.store.fail_reservation(
                            &record.id,
                            Some(record.generation),
                            now,
                            Some("exec claim failed".into()),
                        ) {
                            eprintln!("vivarium: cannot fail exec reservation: {fail_err}");
                        }
                        return Err(err);
                    }
                };
                // Refresh the ownership generation to the claimed one.
                let unit = vivarium_sys::tmux::unit(&fields.agent);
                let cgroup = fields.cgroup.clone().unwrap_or_else(|| {
                    format!(
                        "/user.slice/user-{}.slice/{}/{unit}",
                        vivarium_sys::current_uid(),
                        self.startup_slice
                    )
                });
                if let Err(err) = self.store.record_in_place_ownership(
                    &fields.agent,
                    claimed.generation,
                    &fields.owner_nonce.clone().unwrap_or_default(),
                    &fields.boot_id.clone().unwrap_or_default(),
                    fields
                        .root_pid
                        .and_then(|pid| u32::try_from(pid).ok())
                        .unwrap_or(request.pid),
                    fields.root_start_ticks.unwrap_or(0) as u64,
                    &cgroup,
                    fields.provider.as_deref().unwrap_or(&request.agent),
                    fields.signature.as_deref().unwrap_or_default(),
                ) {
                    self.admission.finish(&fields.agent);
                    if let Err(fail_err) = self.store.fail_reservation(
                        &record.id,
                        Some(claimed.generation),
                        now,
                        Some("cannot record exec ownership".into()),
                    ) {
                        eprintln!("vivarium: cannot fail exec reservation: {fail_err}");
                    }
                    return Err(public_error(err));
                }
                let updated = self
                    .store
                    .ownership_fields(&fields.agent)
                    .map_err(public_error)?
                    .unwrap_or(fields);
                let mut value = exec_prepare_reply(
                    &agent_id,
                    &claimed.id,
                    updated.generation,
                    claimed.reserved_bytes,
                    updated.owner_nonce.clone().unwrap_or_default(),
                    token,
                    adapter,
                    request.io_mode.clone(),
                    updated.cgroup.clone().unwrap_or_default(),
                    &self.startup_slice,
                );
                value["state"] = json!("claimed");
                Ok(value)
            }
            ReservationState::Released
            | ReservationState::Failed
            | ReservationState::Expired
            | ReservationState::Rejected => Err(RpcError::domain(format!(
                "exec reservation already {}",
                record.state.as_str()
            ))),
        }
    }

    /// D96: record the finished workload's cgroup peak into the
    /// shared history estimator (same signature space as `run`).
    /// Unreadable peak => no sample (never fabricate usage).
    fn record_exec_history(&self, signature: Option<&str>, cgroup_rel: &str) {
        let Some(signature) = signature.filter(|s| !s.is_empty()) else {
            return;
        };
        let path = Path::new("/sys/fs/cgroup").join(cgroup_rel.trim_start_matches('/'));
        let Ok(text) = std::fs::read_to_string(path.join("memory.peak")) else {
            return;
        };
        let Ok(peak) = text.trim().parse::<u64>() else {
            return;
        };
        if peak == 0 {
            return;
        }
        let sample = crate::store::Sample {
            peak_bytes: peak,
            cpu_usec: 0,
            memory_source: crate::store::UsageSource::Cgroup,
            cpu_source: crate::store::UsageSource::Unknown,
        };
        if let Err(err) = self.store.sample(signature, &sample) {
            eprintln!("vivarium: cannot record exec history sample: {err}");
        }
    }

    /// Live exec/DaemonSpawn rows for `ls`/`top` (D96): additive
    /// rows built from reservation+ownership state; existing Agent
    /// rows and the 19-field AgentView shape are unchanged (D84).
    fn exec_views(&self) -> Vec<AgentView> {
        let config = load_config(&self.paths.config, None).ok();
        let cores_available = self.backend.platform().cpu_cores();
        let make_view = |id: AgentId,
                         provider: String,
                         state: AgentState,
                         reserved: u64,
                         reason: Option<String>|
         -> AgentView {
            let provider_cfg = config.as_ref().and_then(|cfg| cfg.agents.get(&provider));
            AgentView {
                id,
                agent: provider,
                state,
                priority: vivarium_core::Priority::Interactive,
                memory_reserve_bytes: reserved,
                memory_max_bytes: provider_cfg
                    .and_then(|pc| pc.memory_max_mb)
                    .map(|mb| mb * MIB)
                    .unwrap_or(0),
                cpu_weight: provider_cfg.and_then(|pc| pc.cpu_weight),
                cpu_max: provider_cfg.and_then(|pc| {
                    pc.cpu_max
                        .as_ref()
                        .and_then(|max| max.cores().ok())
                        .and_then(|cores| cpu_quota(cores, cores_available).ok())
                }),
                resource_sources: vivarium_core::config::ResourceSources::default(),
                memory_mb: Metric::Unavailable,
                memory_peak_mb: Metric::Unavailable,
                cpu_percent: Metric::Unavailable,
                processes: Metric::Unavailable,
                pressure: None,
                outcome: None,
                reason,
                gate_position: None,
                lingering_build_count: 0,
                lingering_build_memory_mb: None,
            }
        };
        let mut views = Vec::new();
        if let Ok(rows) = self.store.in_place_ownerships() {
            for fields in rows {
                let reservation_id = format!("exec-{}", fields.agent.0);
                let Ok(Some(record)) = self.store.reservation(&reservation_id) else {
                    continue;
                };
                let state = match record.state {
                    vivarium_core::runtime_model::ReservationState::Active => AgentState::Running,
                    vivarium_core::runtime_model::ReservationState::Starting => {
                        AgentState::Starting
                    }
                    _ => AgentState::Queued,
                };
                let provider = fields.provider.clone().unwrap_or_else(|| "exec".to_owned());
                views.push(make_view(
                    fields.agent.clone(),
                    provider,
                    state,
                    record.reserved_bytes,
                    record.diagnostic.clone(),
                ));
            }
        }
        for worker in self.spawns.values() {
            if worker.finished {
                continue;
            }
            let provider = worker
                .pending
                .as_ref()
                .map(|pending| pending.request.agent.clone())
                .or_else(|| {
                    self.store
                        .ownership_fields(&worker.agent)
                        .ok()
                        .flatten()
                        .and_then(|fields| fields.provider)
                })
                .unwrap_or_else(|| "spawn".to_owned());
            let reserved = self
                .store
                .reservation(&worker.worker_id)
                .ok()
                .flatten()
                .map(|record| record.reserved_bytes)
                .unwrap_or(0);
            let state = if worker.pending.is_some() {
                AgentState::Queued
            } else {
                AgentState::Running
            };
            views.push(make_view(
                worker.agent.clone(),
                provider,
                state,
                reserved,
                None,
            ));
        }
        views
    }

    /// B1/M-3/F4 sweep: terminalize ownership-less or never-verified
    /// exec/spawn reservations past the grace bound (crash between
    /// create/claim/record, hung/SIGSTOPped wrapper). Positive
    /// evidence only: live identity keeps holding.
    fn sweep_exec_leaks(&mut self) {
        const SWEEP_GRACE_S: i64 = 120;
        let now = chrono::Utc::now().timestamp();
        let rows = match self.store.reservations_in_states(&[
            vivarium_core::runtime_model::ReservationState::Queued,
            vivarium_core::runtime_model::ReservationState::Reserved,
            vivarium_core::runtime_model::ReservationState::Starting,
        ]) {
            Ok(rows) => rows,
            Err(err) => {
                eprintln!("vivarium: cannot scan reservations for sweep: {err}");
                return;
            }
        };
        for record in rows {
            let stale = record.updated_at + SWEEP_GRACE_S < now;
            if record.id.starts_with("spawn-") {
                if self.spawns.contains_key(&record.id) || !stale {
                    continue;
                }
                if let Err(err) = self.store.fail_reservation(
                    &record.id,
                    Some(record.generation),
                    now,
                    Some("spawn reservation without live worker".into()),
                ) {
                    eprintln!("vivarium: cannot fail orphaned spawn reservation: {err}");
                }
                continue;
            }
            let Some(agent_id) = record.id.strip_prefix("exec-") else {
                continue;
            };
            let agent = AgentId(agent_id.to_owned());
            let fields = self.store.ownership_fields(&agent).ok().flatten();
            let fail_it = match record.state {
                vivarium_core::runtime_model::ReservationState::Starting => match &fields {
                    None => stale,
                    Some(fields) => {
                        stale && fields.cgroup_inode.is_none() && !exec_identity_matches(fields)
                    }
                },
                vivarium_core::runtime_model::ReservationState::Queued
                | vivarium_core::runtime_model::ReservationState::Reserved => {
                    if !stale {
                        false
                    } else {
                        match &fields {
                            None => true,
                            Some(fields) => !exec_identity_matches(fields),
                        }
                    }
                }
                _ => false,
            };
            if fail_it {
                self.admission.cancel(&agent);
                self.admission.finish(&agent);
                // Frozen machine: Queued/Reserved terminalize via
                // Cancel (release); Starting via LaunchFailed.
                let result =
                    if record.state == vivarium_core::runtime_model::ReservationState::Starting {
                        self.store.fail_reservation(
                            &record.id,
                            Some(record.generation),
                            now,
                            Some("ownership-less exec reservation swept".into()),
                        )
                    } else {
                        let mut current = record.clone();
                        let mut released = Ok(current.clone());
                        for _ in 0..3 {
                            if current.state.is_terminal() {
                                break;
                            }
                            match self.store.release_reservation(
                                &record.id,
                                Some(current.generation),
                                now,
                            ) {
                                Ok(next) => current = next,
                                Err(err) => {
                                    released = Err(err);
                                    break;
                                }
                            }
                        }
                        released.map(|_| current)
                    };
                if let Err(err) = result {
                    eprintln!("vivarium: cannot terminalize leaked exec reservation: {err}");
                }
            }
        }
    }

    /// Daemon-side tracking of InPlaceExec workloads (1 s tick):
    /// activate a reservation once the workload identity (pid, start
    /// ticks, boot id, owner nonce in env) verifies in its scope
    /// cgroup, filling the cgroup inode; release the reservation only
    /// on positive end evidence from the backend.
    pub(super) fn reconcile_execs(&mut self) {
        self.sweep_exec_leaks();
        if self.last_prune_at == 0 || {
            let now = chrono::Utc::now().timestamp();
            now - self.last_prune_at >= 3600
        } {
            let now = chrono::Utc::now().timestamp();
            if let Err(err) = self.store.prune_terminal_exec_data(now) {
                eprintln!("vivarium: cannot prune terminal exec data: {err}");
            }
            self.last_prune_at = now;
        }
        let rows = match self.store.in_place_ownerships() {
            Ok(rows) => rows,
            Err(err) => {
                eprintln!("vivarium: cannot scan exec ownership rows: {err}");
                return;
            }
        };
        let now = chrono::Utc::now().timestamp();
        for fields in rows {
            let reservation_id = format!("exec-{}", fields.agent.0);
            let record = match self.store.reservation(&reservation_id) {
                Ok(Some(record)) => record,
                Ok(None) => continue,
                Err(err) => {
                    eprintln!("vivarium: cannot read exec reservation: {err}");
                    continue;
                }
            };
            if record.state.is_terminal() {
                continue;
            }
            if self.backend.exec_workload_ended(
                fields.root_pid.and_then(|pid| u32::try_from(pid).ok()),
                fields.root_start_ticks.map(|ticks| ticks as u64),
                fields.boot_id.as_deref(),
                fields.cgroup.as_deref(),
            ) {
                // Release: Active -> Released; Starting needs Stop
                // then Exit through the frozen machine.
                let mut current = record;
                for _ in 0..3 {
                    if current.state.is_terminal() {
                        break;
                    }
                    match self.store.release_reservation(
                        &reservation_id,
                        Some(current.generation),
                        now,
                    ) {
                        Ok(next) => current = next,
                        Err(err) => {
                            eprintln!("vivarium: cannot release exec reservation: {err}");
                            break;
                        }
                    }
                }
                if current.state.is_terminal() {
                    self.admission.finish(&fields.agent);
                    self.record_exec_history(
                        fields.signature.as_deref(),
                        fields.cgroup.as_deref().unwrap_or(""),
                    );
                    let event = Event {
                        ts: timestamp(),
                        agent: Some(fields.agent.clone()),
                        kind: "exec".into(),
                        from: None,
                        to: None,
                        reason: Some("workload_exit".into()),
                        mem_mb: None,
                        snapshot: None,
                        count: None,
                        errno: None,
                        admission_memory: None,
                        admission_total: None,
                        admission_fallback_reason: None,
                        diagnostic: None,
                    };
                    if let Err(err) = self.store.event(&event) {
                        eprintln!("vivarium: cannot record exec exit event: {err}");
                    }
                }
                continue;
            }
            // Still running: verify identity and activate/fill inode.
            if record.state == vivarium_core::runtime_model::ReservationState::Starting
                && exec_identity_matches(&fields)
            {
                let _ =
                    self.store
                        .activate_reservation(&reservation_id, Some(record.generation), now);
            }
            if fields.cgroup_inode.is_none() {
                if let (Some(pid), Some(ticks)) = (
                    fields.root_pid.and_then(|pid| u32::try_from(pid).ok()),
                    fields.root_start_ticks,
                ) {
                    if let Ok(Some(evidence)) = vivarium_sys::procfs::evidence(pid) {
                        if evidence.process.start_ticks == ticks as u64 {
                            if let Some(group) = &evidence.cgroup {
                                let unit = vivarium_sys::tmux::unit(&fields.agent);
                                if group.rsplit('/').next() == Some(unit.as_str()) {
                                    if let Some(inode) = vivarium_sys::cgroup::inode_of(group) {
                                        let _ = self.store.fill_in_place_cgroup(
                                            &fields.agent,
                                            group,
                                            inode,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    fn get(&self, id: &AgentId) -> Result<Agent> {
        self.agents.get(id).cloned().context("agent not found")
    }

    fn put(&mut self, agent: Agent, event: Option<Event>) -> Result<()> {
        self.store
            .save(&agent, event.as_ref())
            .context("failed to save agent")?;
        self.agents.insert(agent.id.clone(), agent);
        Ok(())
    }

    fn change(
        &mut self,
        agent: Agent,
        state: AgentState,
        reason: &str,
        cp: Option<u64>,
    ) -> Result<()> {
        self.change_with_history(agent, state, reason, cp, None, None)
    }

    fn change_with_history(
        &mut self,
        mut agent: Agent,
        state: AgentState,
        reason: &str,
        cp: Option<u64>,
        history: Option<FinishedSample>,
        restored: Option<&RestoreOutcome>,
    ) -> Result<()> {
        let from = agent.state;
        if !(from.can_transition_to(state)
            || (from == AgentState::Evicted
                && state == AgentState::Queued
                && reason == "user_resume"))
        {
            bail!("invalid agent state transition from {from:?} to {state:?}");
        }
        let event = Event {
            ts: timestamp(),
            agent: Some(agent.id.clone()),
            kind: "state".into(),
            from: Some(from),
            to: Some(state),
            reason: Some(reason.into()),
            mem_mb: self
                .metrics
                .get(&agent.id)
                .map(|m| m.sample.memory_current / MB),
            snapshot: cp.map(|cp| format!("cp-{cp}")),
            count: None,
            errno: None,
            admission_memory: None,
            admission_total: None,
            admission_fallback_reason: None,
            diagnostic: restored
                .as_ref()
                .filter(|result| !result.preserved.is_empty())
                .map(|result| {
                    format!(
                        "Restore preserved paths with local changes: {:?}",
                        result.preserved
                    )
                }),
        };
        agent.state = state;
        agent.reason = Some(reason.into());
        agent.outcome = history.as_ref().map(|sample| sample.outcome);
        let ended = agent.ownership.is_none()
            && matches!(
                state,
                AgentState::Done | AgentState::Error | AgentState::Evicted
            );
        if ended {
            agent.throttle = Throttle::default();
        }
        let id = agent.id.clone();
        let history = if ended {
            agent
                .launch
                .take()
                .zip(history)
                .map(|(launch, sample)| (launch.seq, sample))
        } else {
            None
        };
        let history_error = self
            .store
            .save_agent(
                &agent,
                Some(&event),
                history,
                restored.map(|result| result.saved),
            )
            .context("failed to save agent")?;
        if let (Some((launch, _)), Some(err)) = (history, history_error) {
            eprintln!("vivarium: cannot save agent history for {id}: {err}");
            self.retry_finished_history(launch);
        }
        self.agents.insert(id.clone(), agent);
        if ended && self.retire_agent_shims(&id).is_err() {
            eprintln!("vivarium: cannot remove PATH shims for {id}");
        }
        Ok(())
    }

    fn estimate(&self, signature: &CommandSignature, config: AdmissionConfig) -> Result<u64> {
        estimate_from_store(&self.store, signature, config)
    }

    fn agent_estimate(
        &self,
        agent: &str,
        repo: &Path,
        config: &Config,
        provider: &AgentConfig,
        capacity: u64,
        binary: Option<&BinaryIdentity>,
    ) -> Result<(u64, ResourceSource)> {
        let (signature, legacy) = agent_signatures(repo, agent, provider)?;
        let peaks = self.store.agent_peaks(&signature, &legacy)?;
        let quantile = quantile(&peaks, config.admission.estimate_quantile);
        let bound = if let Some(binary) = binary.filter(|_| capacity > 0) {
            active_bound(
                self.store
                    .bound_samples(&signature, binary, config.history.limited_ttl_runs)?,
                config.history,
                chrono::Utc::now().timestamp(),
                capacity,
                None,
            )
        } else {
            None
        };
        let estimate = match (quantile, bound) {
            (_, Some(bound)) => {
                let inflated = config.admission.inflate_bytes(bound.bytes);
                if bound.capped || inflated > bound.cap {
                    eprintln!("vivarium: memory history for {agent} reached its reservation cap. Review or set a manual memory max with --memory-max or memory_max_mb.");
                }
                let from_quantile = quantile.map_or(0, |peak| config.admission.inflate_bytes(peak));
                config
                    .admission
                    .floor_bytes(from_quantile.max(inflated.min(bound.cap)))
            }
            (quantile, None) => config.admission.estimate_bytes(quantile),
        };
        let source = if quantile.is_some() || bound.is_some() {
            ResourceSource::History
        } else {
            ResourceSource::Default
        };
        Ok((estimate, source))
    }

    fn legacy_uncapped_estimate(&self, agent: &Agent, config: &Config) -> Result<u64> {
        let fallback = agent
            .estimate
            .max(config.admission.estimate_bytes(None))
            .max(AdmissionConfig::default().estimate_bytes(None));
        let Some(provider) = agent
            .command
            .as_ref()
            .or_else(|| config.agents.get(&agent.provider))
        else {
            return Ok(fallback);
        };
        let capacity = self
            .backend
            .platform()
            .host_memory()
            .map_or(0, |host| host.total);
        let binary = binary_identity(&agent.repo, &provider.cmd);
        let (estimate, _) = self.agent_estimate(
            &agent.provider,
            &agent.repo,
            config,
            provider,
            capacity,
            binary.as_ref(),
        )?;
        Ok(fallback.max(estimate))
    }

    fn agent_for_run(&self, run: &Run) -> Option<&Agent> {
        let request_id = run.request_id.as_ref()?;
        self.agents
            .values()
            .find(|agent| agent.request_id.as_ref() == Some(request_id))
    }

    fn run_prepared(
        &mut self,
        run: Run,
        repo: PathBuf,
        config: Config,
        binary: Option<&BinaryIdentity>,
    ) -> Result<AgentView> {
        if let Some(agent) = self.agent_for_run(&run) {
            return Ok(self.view(agent));
        }
        anyhow::ensure!(self.workers.lifecycle_available(), Busy);
        let provider = config
            .agents
            .get(&run.agent)
            .context("specify a supported agent")?;
        let mut sources = config.resource_sources(&run.agent);
        let sample = self.sample_admission_memory();
        let max = prefer_cli(
            run.memory_max_bytes,
            provider.memory_max_mb.map(|mb| mb * MIB),
            &mut sources.memory_max,
        );
        if let Some(max) = run.memory_max_bytes {
            anyhow::ensure!(
                max >= MIN_MEMORY_MAX_MB * MIB,
                "--memory-max must be at least {MIN_MEMORY_MAX_MB} MiB"
            );
        }
        let enforced_max = max.filter(|_| self.caps.delegated_memory);
        if max.is_some() && enforced_max.is_none() {
            eprintln!("vivarium: this host cannot enforce the requested hard memory cap");
        }
        let reserve = prefer_cli(
            run.memory_reserve_bytes,
            provider.memory_reserve_mb.map(|mb| mb * MIB),
            &mut sources.memory_reserve,
        );
        let (uncapped_estimate, explicit_reserve) = match reserve {
            Some(reserve)
                if sources.memory_reserve != ResourceSource::Repo
                    || !config.repo_reserve_needs_estimate(&run.agent) =>
            {
                anyhow::ensure!(reserve >= MIB, "memory reserve must be at least 1 MiB");
                (config.admission.floor_bytes(reserve), true)
            }
            repo_floor => {
                let (bytes, source) = self.agent_estimate(
                    &run.agent,
                    &repo,
                    &config,
                    provider,
                    sample.total_limit_bytes(),
                    binary,
                )?;
                if let Some(floor) = repo_floor.filter(|&floor| floor > bytes) {
                    (floor, true)
                } else {
                    sources.memory_reserve = source;
                    (bytes, false)
                }
            }
        };
        let estimate = admission_reserve(
            uncapped_estimate,
            max.unwrap_or(u64::MAX),
            sources,
            self.caps.delegated_memory,
        );
        let memory_max = if let Some(max) = max {
            anyhow::ensure!(
                max > 0 && (max >= estimate || (!explicit_reserve && enforced_max.is_none())),
                "memory max must be positive and at least the memory reserve ({estimate} bytes)"
            );
            max
        } else {
            sources.memory_max = ResourceSource::Default;
            config.admission.memory_max_bytes(estimate)
        };
        let cpu_weight = prefer_cli(run.cpu_weight, provider.cpu_weight, &mut sources.cpu_weight);
        if let Some(weight) = cpu_weight {
            anyhow::ensure!(
                (1..=10_000).contains(&weight),
                "CPU weight must be between 1 and 10000"
            );
        } else {
            sources.cpu_weight = ResourceSource::Default;
        }
        let cpu_cores = if let Some(cores) = run.cpu_max {
            anyhow::ensure!(
                cores.is_finite() && cores >= MIN_CPU_MAX_CORES,
                "--cpu-max must be at least {MIN_CPU_MAX_CORES} cores (5%)"
            );
            sources.cpu_max = ResourceSource::Cli;
            Some(cores)
        } else if let Some(max) = &provider.cpu_max {
            Some(max.cores().map_err(|err| anyhow!("{err}"))?)
        } else {
            sources.cpu_max = ResourceSource::Default;
            None
        };
        let cpu_max = cpu_cores
            .map(|cores| cpu_quota(cores, self.backend.platform().cpu_cores()))
            .transpose()?;
        let priority = prefer_cli(run.priority, provider.priority, &mut sources.priority)
            .unwrap_or_else(|| {
                sources.priority = ResourceSource::Default;
                Priority::Interactive
            });
        let mut random = [0u8; 6];
        getrandom::getrandom(&mut random).map_err(|_| anyhow!("cannot generate an agent ID"))?;
        let id = AgentId(random.iter().map(|byte| format!("{byte:02x}")).collect());
        if self.agents.contains_key(&id) {
            bail!("agent ID collision, please retry");
        }
        let agent = Agent {
            id: id.clone(),
            provider: run.agent,
            request_id: run.request_id,
            resume_requests: Default::default(),
            restore_requests: Default::default(),
            repo,
            worktree: None,
            worktree_setup_required: true,
            ownership: None,
            state: AgentState::Queued,
            priority,
            estimate,
            uncapped_estimate: Some(uncapped_estimate),
            memory_max,
            cpu_weight,
            cpu_max,
            resource_sources: sources,
            command: Some(provider.clone()),
            launch: None,
            outcome: None,
            reason: None,
            throttle: Throttle::default(),
            stop_intent: None,
            pending_restart: None,
        };
        let job = job(&agent, self.caps.delegated_memory);
        self.ensure_admission_capacity(&sample, job.expected_peak_bytes)?;
        self.refresh_admission_usage();
        self.change(agent.clone(), AgentState::Queued, "admission", None)?;
        self.submit_admission(agent, job, sample)?;
        Ok(self.view(&self.get(&id)?))
    }

    fn ensure_admission_capacity(
        &self,
        sample: &AdmissionSample,
        reservation: Option<u64>,
    ) -> Result<()> {
        let memory = self.admission.check_memory(sample, reservation);
        if memory.exceeds_capacity(memory.r_new_bytes) {
            return Err(RpcError::domain(memory.capacity_diagnostic()).into());
        }
        Ok(())
    }

    fn submit_admission(&mut self, agent: Agent, job: Job, sample: AdmissionSample) -> Result<()> {
        let decision = self.admission.submit(job, sample)?;
        self.finish_submission(agent, decision)
    }

    fn finish_submission(&mut self, agent: Agent, decision: Decision) -> Result<()> {
        self.record_admission(
            "admission",
            Some(&agent.id),
            decision.reason.as_str(),
            &decision.memory,
        );
        if decision.admitted() {
            self.apply_admission(decision)?;
        } else {
            self.update_queue_reason(agent, decision.reason, &decision.memory)?;
        }
        Ok(())
    }

    fn update_queue_reason(
        &mut self,
        agent: Agent,
        reason: Reason,
        memory: &MemoryDecision,
    ) -> Result<bool> {
        let display = if reason == Reason::ReservationExceedsCapacity {
            format!("{} ({})", reason.as_str(), memory.capacity_diagnostic())
        } else if memory.a_bound == vivarium_core::admission::MemoryBound::Unavailable {
            // D98: the queue reason names the fail-closed cause.
            "domain_metrics_unavailable".to_owned()
        } else {
            reason.as_str().into()
        };
        if agent.reason.as_deref() != Some(&display) {
            let state = agent.state;
            self.change(agent, state, &display, None)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn record_admission(
        &self,
        kind: &str,
        agent: Option<&AgentId>,
        reason: &str,
        memory: &MemoryDecision,
    ) {
        let event = Event {
            ts: timestamp(),
            agent: agent.cloned(),
            kind: kind.into(),
            reason: Some(reason.into()),
            from: None,
            to: None,
            mem_mb: None,
            snapshot: None,
            count: None,
            errno: None,
            admission_memory: Some(AvailableMemory {
                bytes: memory.a_bytes,
                bound: memory.a_bound.clone(),
            }),
            admission_total: Some(memory.total.clone()),
            admission_fallback_reason: memory.cgroup_fallback_reason.clone(),
            diagnostic: (reason == Reason::ReservationExceedsCapacity.as_str())
                .then(|| memory.capacity_diagnostic()),
        };
        if self.store.event(&event).is_err() {
            eprintln!("vivarium: cannot record admission decision");
        }
    }

    fn apply_admission(&mut self, decision: Decision) -> Result<()> {
        let mut agent = self.get(&decision.id)?;
        if !agent.state.treatment().requires_admission
            || agent.ownership.is_some()
            || self.flights.contains_key(&decision.id)
        {
            bail!("stored agent state does not match the queue");
        }
        agent.estimate = decision.memory.r_new_bytes;
        if let Err(err) = self.start_launch(agent) {
            self.admission.finish(&decision.id);
            let agent = self.get(&decision.id)?;
            self.change(agent, AgentState::Error, "launch_failed", None)?;
            return Err(err);
        }
        Ok(())
    }

    fn check_current_ownership(&self, record: &OwnershipRecord) -> Result<Agent> {
        let agent = self.get(&record.agent)?;
        anyhow::ensure!(
            agent.ownership.as_ref() == Some(record),
            "agent changed during background work"
        );
        Ok(agent)
    }

    fn complete_stop(&mut self, agent: Agent) -> Result<()> {
        self.complete_stop_with_usage(agent, enforce::EndUsage::default())
    }

    fn complete_stop_with_usage(&mut self, mut agent: Agent, end: enforce::EndUsage) -> Result<()> {
        let intent = agent.stop_intent.take().context("no stop record")?;
        let id = agent.id.clone();
        let history = self.finished_sample(&agent, end, false, intent.state == AgentState::Evicted);
        agent.ownership = None;
        let requeue = (intent.state == AgentState::Evicted).then(|| {
            agent.estimate = agent_reserve(&agent, self.caps.delegated_memory);
            job(&agent, self.caps.delegated_memory)
        });
        if intent.state == AgentState::Evicted {
            // W-4: the re-admission launch decides session-resume vs
            // process re-run; only the work-file status (from the
            // eviction checkpoint) is recorded here.
            agent.pending_restart = Some(PendingRestart {
                work_files: if intent.checkpoint.is_some() {
                    WorkFileStatus::PreservedByCheckpoint
                } else {
                    WorkFileStatus::Unknown
                },
            });
        }
        self.change_with_history(
            agent,
            intent.state,
            &intent.reason,
            intent.checkpoint,
            history,
            None,
        )?;
        self.metrics.remove(&id);
        self.observations.remove(&id);
        self.forget_controls(&id);
        self.stop_retry.remove(&id);
        self.checkpoint_holds.remove(&id);
        if let Some(job) = requeue {
            self.admission.evict(job);
        } else {
            self.admission.cancel(&id);
            self.admission.finish(&id);
        }
        Ok(())
    }

    fn observe_unverified(
        &mut self,
        mut agent: Agent,
        exited: bool,
        exit_code: Metric<i32>,
        end: enforce::EndUsage,
    ) -> Result<()> {
        self.monitored.remove(&agent.id);
        self.admission.update_usage(&agent.id, Metric::Unavailable);
        if exited {
            if agent.stop_intent.is_some() {
                return self.complete_stop_with_usage(agent, end);
            }
            let id = agent.id.clone();
            let normal_exit = end
                .normal_exit
                .unwrap_or(matches!(exit_code, Metric::Value(0..=127)));
            let history = self.finished_sample(&agent, end, normal_exit, false);
            let (state, reason) = if history
                .as_ref()
                .is_some_and(|sample| sample.outcome == SampleOutcome::OomKilled)
            {
                (AgentState::Error, "memory_oom")
            } else if matches!(exit_code, Metric::Value(code) if code != 0) {
                (AgentState::Error, "session_exit_nonzero")
            } else if matches!(exit_code, Metric::Unavailable)
                && (agent.state == AgentState::Error
                    || matches!(
                        agent.reason.as_deref(),
                        Some("launch_prepared" | "launch_recovered" | "launch_failed")
                    ))
            {
                (AgentState::Error, "launch_interrupted")
            } else {
                (AgentState::Done, "session_ended")
            };
            agent.ownership = None;
            self.change_with_history(agent, state, reason, None, history, None)?;
            self.admission.finish(&id);
            self.forget_controls(&id);
            self.checkpoint_holds.remove(&id);
            self.metrics.remove(&id);
            self.observations.remove(&id);
        } else if agent.reason.as_deref() != Some("ownership_unverified") {
            self.change(agent, AgentState::Error, "ownership_unverified", None)?;
        }
        Ok(())
    }

    fn resume(&mut self, id: &AgentId, request_id: Option<String>) -> Result<AgentView> {
        let mut agent = self.get(id)?;
        if request_id
            .as_ref()
            .is_some_and(|request_id| agent.resume_requests.contains(request_id))
        {
            return Ok(self.view(&agent));
        }
        if agent.state == AgentState::Starting {
            // The launch worker owns the receipt fields while Starting.
            if let Some(request_id) = request_id {
                self.store.record_starting_resume(id, &request_id)?;
                agent.resume_requests.insert(request_id);
                self.agents.insert(id.clone(), agent.clone());
            }
            return Ok(self.view(&agent));
        }
        if self.flights.contains_key(id) {
            bail!("agent already has pending work");
        }
        if agent.ownership.is_some() {
            bail!("cannot resume: a run record still exists");
        }
        anyhow::ensure!(
            self.store.pending_restore(id)?.is_none(),
            "a checkpoint restore is pending"
        );
        anyhow::ensure!(self.workers.lifecycle_available(), Busy);
        let sample = self.sample_admission_memory();
        let job = job(&agent, self.caps.delegated_memory);
        let queued_reservation = self
            .admission
            .queued_reservations()
            .find_map(|(queued_id, bytes)| (queued_id == id).then_some(bytes));
        self.ensure_admission_capacity(&sample, queued_reservation.or(job.expected_peak_bytes))?;
        self.refresh_admission_usage();
        let identified = request_id.is_some();
        agent.resume_requests.extend(request_id);
        if agent.state != AgentState::Queued {
            self.next_generation(id);
            agent.stop_intent = None;
            // W-4: a user restart is not a checkpoint recovery. Keep an
            // eviction context already recorded for this restart.
            if agent.pending_restart.is_none() {
                agent.pending_restart = Some(PendingRestart {
                    work_files: WorkFileStatus::NotApplicable,
                });
            }
            self.change(agent, AgentState::Queued, "user_resume", None)?;
            agent = self.get(id)?;
        } else if identified {
            self.put(agent.clone(), None)?;
        }
        if queued_reservation.is_some() {
            if let Some(decision) = self.admission.recheck(id, sample) {
                self.finish_submission(agent, decision)?;
            }
        } else {
            self.submit_admission(agent, job, sample)?;
        }
        Ok(self.view(&self.get(id)?))
    }

    fn attach_target(&self, id: &AgentId, tty: &Path, term: &str) -> Result<OwnershipRecord> {
        let valid_terminal = tty.parent() == Some(Path::new("/dev/pts"))
            && tty
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()));
        if !valid_terminal || term.is_empty() || term.len() > 128 {
            bail!("run attach from a valid terminal");
        }
        self.get(id)?.ownership.context("agent is not running")
    }

    fn hook(&mut self, record: &OwnershipRecord, kind: &str) -> Result<()> {
        let agent = self.check_current_ownership(record)?;
        let (state, reason) = match kind {
            "agent-turn-complete" | "stop" | "idle" => (AgentState::Idle, "agent_turn_complete"),
            "waiting-input" | "notification" => (AgentState::WaitingInput, "agent_waiting_input"),
            "running" => (AgentState::Running, "agent_running"),
            _ => bail!("unsupported agent event"),
        };
        if agent.stop_intent.is_none()
            && agent.state.treatment().has_live_scope
            && agent.state != AgentState::Throttled
            && agent.state.can_transition_to(state)
        {
            self.change(agent, state, reason, None)?;
            self.trust_hook(&record.agent);
        }
        Ok(())
    }

    fn view(&self, agent: &Agent) -> AgentView {
        let (lingering_build_count, lingering_build_memory_mb) = self.lingering_builds(&agent.id);
        let sample = self
            .metrics
            .get(&agent.id)
            .filter(|metrics| metrics.at.elapsed() <= SAMPLE_INTERVAL * 2);
        AgentView {
            id: agent.id.clone(),
            agent: agent.provider.clone(),
            state: agent.state,
            priority: agent.priority,
            memory_reserve_bytes: agent.estimate,
            memory_max_bytes: agent.memory_max,
            cpu_weight: agent.cpu_weight,
            cpu_max: agent.cpu_max,
            resource_sources: agent.resource_sources,
            memory_mb: sample.map_or(Metric::Unavailable, |m| {
                Metric::Value(m.sample.memory_current / MB)
            }),
            memory_peak_mb: sample.map_or(Metric::Unavailable, |m| mb(m.sample.memory_peak)),
            cpu_percent: sample.map_or(Metric::Unavailable, |m| m.cpu_percent),
            processes: sample.map_or(Metric::Unavailable, |m| m.sample.pids),
            pressure: self.pressure_label.clone(),
            outcome: agent.outcome,
            reason: agent.reason.clone(),
            lingering_build_count,
            lingering_build_memory_mb,
            gate_position: self
                .tickets
                .values()
                .filter(|ticket| ticket.agent.as_ref() == Some(&agent.id))
                .filter_map(|ticket| ticket.position)
                .min(),
        }
    }
}

fn mb(metric: Metric<u64>) -> Metric<u64> {
    match metric {
        Metric::Value(n) => Metric::Value(n / MB),
        Metric::Unavailable => Metric::Unavailable,
    }
}

pub(crate) fn repository(cwd: &Path) -> Result<PathBuf> {
    let output = vivarium_sys::run_bounded(
        Command::new("git")
            .args(["rev-parse", "--show-toplevel"])
            .current_dir(cwd),
        vivarium_sys::GIT_METADATA_TIMEOUT,
    )?;
    if !output.status.success() {
        bail!("run this inside a git repository");
    }
    let path = std::str::from_utf8(&output.stdout)?.trim_end_matches('\n');
    Ok(Path::new(path).canonicalize()?)
}

fn public_error(err: anyhow::Error) -> RpcError {
    // Return only our caller-facing context. Platform errors can contain private identities.
    work::work_error(&err)
}

#[cfg(test)]
mod tests;
