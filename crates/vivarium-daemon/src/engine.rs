mod admission;
mod detect;
mod enforce;
mod exec;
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
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use vivarium_core::admission::{Admission, AdmissionSample, Job, Reason};
use vivarium_core::config::{
    Config, ResourceSource, ResourceSources, MB, MIN_CPU_MAX_CORES, MIN_MEMORY_MAX_MB,
};
#[cfg(test)]
use vivarium_core::config::AgentConfig;
use vivarium_core::gate::{BuildCgroup, BuildGate, BuildUsage};
use vivarium_core::history::{BinaryIdentity, CommandSignature, SampleOutcome};
use vivarium_core::pressure::PressureController;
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
use crate::providers::{PendingRestart, WorkFileStatus};
use crate::rpc::{Message, Reply, RpcError, Socket};
use crate::store::{Agent, FinishedSample, StopIntent, Store, Throttle};
use work::{skip_busy, Busy, Flight, Workers};

use admission::{
    admission_reserve, agent_reserve, agent_signatures, automatic_reserve, cap_is_enforceable,
    cpu_quota, estimate_from_store, job, manual_memory_max, prefer_cli, signature_string,
};
use exec::{
    ExecPrepare, PreparedExec, exec_params_hash, exec_refusal_detail, parse, prepare_exec,
    reservation_rpc,
};
#[cfg(test)]
use exec::exec_identity_matches;

const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
const TERM_GRACE: Duration = Duration::from_secs(2);
/// Scheduler ingress queue bound (messages).
const SCHEDULER_CHANNEL_CAPACITY: usize = 128;
/// Longest accepted TERM value (bytes) for attach.
const MAX_TERM_LEN: usize = 128;

/// Host operations beyond the resource-control methods shared in `Platform`.
/// The executable supplies this adapter at its platform boundary.
pub trait Backend: Send + Sync + 'static {
    fn platform(&self) -> &dyn Platform;
    fn create_worktree(&self, repo: &Path, id: &AgentId, copy: &[String]) -> Result<PathBuf>;
    fn verify_worktree(
        &self,
        _repo: &Path,
        _id: &AgentId,
        _path: &Path,
        _setup_required: bool,
    ) -> Result<()> {
        bail!("worktree verification is unavailable")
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
        _record: &OwnershipRecord,
        _copy: &[String],
        _registration: &dyn CheckpointRegistration,
    ) -> Result<u64> {
        bail!("checkpoint snapshot is unavailable")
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
        _worktree: &Path,
        _id: &AgentId,
        _cp: u64,
        _copy: &[String],
        _registration: &dyn CheckpointRegistration,
        _journal: impl FnMut(RestoreUpdate<'_>) -> Result<()>,
    ) -> Result<RestoreOutcome> {
        bail!("checkpoint restore is unavailable")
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
    /// Standalone placement probe for `vivarium exec` (ARCH section 2.1/2.6):
    /// the frozen diagnostic code refusing this caller, if any. The
    /// default refuses fail-closed; the Linux backend overrides it
    /// with the sys probe.
    fn exec_refusal(&self, _pid: u32, _program: &str) -> Option<&'static str> {
        Some("domain_metrics_unavailable")
    }
    /// Positive-evidence end check for an InPlaceExec workload: the
    /// recorded main process is gone/mismatched AND its cgroup is gone
    /// or empty. The default never reports ended (fail-closed); the
    /// Linux backend overrides it with the /proc + cgroupfs check.
    /// Program exec'd (through the scope) as the DaemonSpawn
    /// supervisor; must dispatch `--vivarium-supervise`.
    fn supervisor_program(&self) -> std::path::PathBuf {
        std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("vivarium"))
    }
    fn exec_workload_ended(
        &self,
        _root_pid: Option<u32>,
        _root_start_ticks: Option<u64>,
        _boot_id: Option<&str>,
        _cgroup: Option<&str>,
    ) -> bool {
        false
    }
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
        let (sender, messages) = crate::rpc::scheduler_channel(SCHEDULER_CHANNEL_CAPACITY);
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


#[derive(Default, Deserialize)]
struct Follow {
    #[serde(default)]
    after: i64,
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
        agent.set_reason(Some(reason.into()));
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
        let random =
            vivarium_sys::random_bytes(6).map_err(|_| anyhow!("cannot generate an agent ID"))?;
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
            capacity_reason: false,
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
        if !valid_terminal || term.is_empty() || term.len() > MAX_TERM_LEN {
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
