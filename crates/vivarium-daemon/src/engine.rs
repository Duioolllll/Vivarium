mod detect;
mod enforce;
mod gating;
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
    Admission, AdmissionSample, AvailableMemory, Decision, Job, MemoryDecision,
};
use vivarium_core::config::{AdmissionConfig, Config, MB};
use vivarium_core::gate::{BuildCgroup, BuildGate, BuildUsage};
use vivarium_core::history::{CommandSignature, History};
use vivarium_core::pressure::PressureController;
use vivarium_core::{
    AgentId, AgentState, Capabilities, CgroupUsage, Event, HostMemory, Limits, Metric,
    OwnershipRecord, Platform, Priority,
};

use crate::integration::{
    executable, load_config, prepare_command, retire_shims, Paths, RETIRED_SHIMS,
};
use crate::rpc::{Message, Reply, RpcError, Socket};
use crate::store::{Agent, StopIntent, Store, Throttle};
use work::{skip_busy, Busy, Flight, Workers};

const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
const TERM_GRACE: Duration = Duration::from_secs(2);

/// Host operations beyond the resource-control methods shared in `Platform`.
/// The executable supplies this adapter at its platform boundary.
pub trait Backend: Send + Sync + 'static {
    fn platform(&self) -> &dyn Platform;
    fn create_worktree(&self, repo: &Path, id: &AgentId, copy: &[String]) -> Result<PathBuf>;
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
    fn snapshot(&self, record: &OwnershipRecord, copy: &[String]) -> Result<u64>;
    /// Persist the auto-snapshot before applying the requested checkpoint.
    fn restore(
        &self,
        worktree: &Path,
        id: &AgentId,
        cp: u64,
        copy: &[String],
        persist: impl FnOnce(u64) -> Result<()>,
    ) -> Result<u64>;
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
    pub memory_mb: Metric<u64>,
    pub memory_peak_mb: Metric<u64>,
    pub cpu_percent: Metric<f64>,
    pub processes: Metric<u64>,
    pub pressure: Option<String>,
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

impl<B: Backend> Daemon<B> {
    pub fn new(backend: B, paths: Paths) -> Self {
        Self { backend, paths }
    }

    pub fn serve(self) -> Result<()> {
        self.paths.prepare()?;
        let socket = Socket::bind(&self.paths.socket, &self.paths.runtime.join("daemon.lock"))?;
        let (sender, messages) = mpsc::sync_channel(128);
        let mut engine = Engine::new(self.backend, self.paths)?;
        let worker = std::thread::Builder::new()
            .name("vivarium-scheduler".into())
            .spawn(move || engine.schedule(messages))?;
        let result = socket.serve(sender);
        // On a listener failure, established clients might still hold the scheduler sender.
        if result.is_ok() {
            worker
                .join()
                .map_err(|_| anyhow!("scheduler has stopped"))?;
        }
        result
    }
}

struct LiveMetrics {
    sample: CgroupUsage,
    at: Instant,
    cpu_percent: Metric<f64>,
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
    tools_available: [bool; 2],
    last_slow_step: Option<Duration>,
}

fn timestamp() -> String {
    Local::now().to_rfc3339_opts(SecondsFormat::Secs, false)
}

fn job(agent: &Agent) -> Job {
    Job {
        id: agent.id.clone(),
        priority: agent.priority,
        expected_peak_bytes: Some(agent.estimate),
    }
}

fn signature_string(signature: &CommandSignature) -> Result<String> {
    Ok(serde_json::to_string(&(&signature.repo, &signature.argv))?)
}

fn parse<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params).map_err(|_| RpcError::invalid())
}

#[derive(Deserialize)]
struct ById {
    id: AgentId,
}

#[derive(Deserialize)]
struct Run {
    agent: String,
    repo: PathBuf,
    priority: Priority,
}

#[derive(Deserialize)]
struct Restore {
    id: AgentId,
    cp: u64,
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
        let store = Store::open(&paths.state.join("vivarium.sqlite3"))?;
        let mut admission = Admission::new(config.admission);
        let docker = crate::docker::Tracker::recover(&store, &mut admission)?;
        let cores = std::thread::available_parallelism().map_or(1, |cores| cores.get());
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
            allow_eviction_without_checkpoint: config.allow_eviction_without_checkpoint,
            memory_critical: false,
            shims_dirty: true,
            shims_cleanup_active: false,
            caps: backend.platform().capabilities(),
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
            pressure_label: None,
            cpu_weight: None,
            cpu_max: None,
            io_weight: None,
            start: Instant::now(),
        };
        engine.recover_builds()?;
        engine.recover()?;
        Ok(engine)
    }

    fn recover(&mut self) -> Result<()> {
        // Seed reservations before considering any queued jobs.
        let mut agents = self.store.agents()?;
        for agent in &mut agents {
            // Older rows recorded one throttle cause in the display reason.
            if agent.state == AgentState::Throttled && agent.throttle.reason().is_none() {
                agent.throttle = Throttle::from_reason(agent.reason.as_deref());
            }
            if agent.ownership.is_some() {
                self.admission.recover(job(agent), Metric::Unavailable)?;
                if agent.reason.as_deref() == Some("eviction_checkpoint_failed") {
                    self.checkpoint_holds.insert(agent.id.clone());
                }
            }
            self.agents.insert(agent.id.clone(), agent.clone());
        }
        for agent in agents.iter().filter(|agent| agent.ownership.is_some()) {
            if agent.stop_intent.is_some() {
                self.queue_stop(agent.clone(), &mut Vec::new())?;
            } else {
                self.start_monitor(agent.clone()).or_else(skip_busy)?;
            }
        }
        for mut agent in agents.into_iter().filter(|a| a.ownership.is_none()) {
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
                self.admission
                    .submit(job(&agent), AdmissionSample::UNAVAILABLE)?;
            }
        }
        Ok(())
    }

    fn handle(&mut self, client: u64, method: &str, params: Value) -> Result<Reply, RpcError> {
        let value = match method {
            "ls" | "top" => json!(self
                .agents
                .values()
                .map(|agent| self.view(agent))
                .collect::<Vec<_>>()),
            "events.follow" => {
                let Follow { after } = parse(params)?;
                return Ok(Reply::Follow(after.max(0)));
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
            "doctor" => json!({
                "platform": self.caps,
                "docker_unreachable": self.docker.unreachable_endpoints(),
                "degraded_agents": self.control_status.iter()
                    .filter(|(_, status)| **status == enforce::ControlStatus::Degraded)
                    .map(|(id, _)| id).collect::<Vec<_>>(),
                "tmux": self.tools_available[0],
                "git": self.tools_available[1],
                "control": if self.caps.delegated_memory { "cgroup-v2" } else { "process-group" },
            }),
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
        mut agent: Agent,
        state: AgentState,
        reason: &str,
        cp: Option<u64>,
    ) -> Result<()> {
        let from = agent.state;
        if !from.can_transition_to(state) {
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
        };
        agent.state = state;
        agent.reason = Some(reason.into());
        let ended = agent.ownership.is_none()
            && matches!(
                state,
                AgentState::Done | AgentState::Error | AgentState::Evicted
            );
        if ended {
            agent.throttle = Throttle::default();
        }
        let id = agent.id.clone();
        self.put(agent, Some(event))?;
        if ended && self.retire_agent_shims(&id).is_err() {
            eprintln!("vivarium: cannot remove PATH shims for {id}");
        }
        Ok(())
    }

    fn estimate(&self, signature: &CommandSignature, config: AdmissionConfig) -> Result<u64> {
        let mut history = History::default();
        for sample in self.store.samples(&signature_string(signature)?)? {
            history.record(
                signature.clone(),
                Metric::Value(sample.peak_bytes),
                Metric::Value(sample.cpu_usec),
            );
        }
        Ok(config.estimate_bytes(history.memory_quantile(signature, config.estimate_quantile)))
    }

    fn run(&mut self, run: Run, repo: PathBuf, config: Config) -> Result<AgentView> {
        anyhow::ensure!(self.workers.lifecycle_available(), Busy);
        if !config.agents.contains_key(&run.agent) {
            bail!("specify a supported agent");
        }
        let mut random = [0u8; 6];
        getrandom::getrandom(&mut random).map_err(|_| anyhow!("cannot generate an agent ID"))?;
        let id = AgentId(random.iter().map(|byte| format!("{byte:02x}")).collect());
        if self.agents.contains_key(&id) {
            bail!("agent ID collision, please retry");
        }
        let provider = &config.agents[&run.agent];
        let signature = CommandSignature::new(&repo, std::slice::from_ref(&provider.cmd));
        let estimate = self.estimate(&signature, config.admission)?;
        let agent = Agent {
            id: id.clone(),
            provider: run.agent,
            repo,
            worktree: None,
            ownership: None,
            state: AgentState::Queued,
            priority: run.priority,
            estimate,
            memory_max: config.admission.memory_max_bytes(estimate),
            reason: None,
            throttle: Throttle::default(),
            stop_intent: None,
        };
        self.change(agent.clone(), AgentState::Queued, "admission", None)?;
        self.enqueue(&agent)?;
        Ok(self.view(&self.get(&id)?))
    }

    fn enqueue(&mut self, agent: &Agent) -> Result<()> {
        let host = self.admission_memory();
        let decision = self.admission.submit(job(agent), host)?;
        self.record_admission(
            "admission",
            Some(&agent.id),
            decision.reason.as_str(),
            &decision.memory,
        );
        if decision.admitted() {
            self.apply_admission(decision)?;
        }
        Ok(())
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
        };
        if self.store.event(&event).is_err() {
            eprintln!("vivarium: cannot record admission decision");
        }
    }

    fn apply_admission(&mut self, decision: Decision) -> Result<()> {
        let agent = self.get(&decision.id)?;
        if !agent.state.treatment().requires_admission
            || agent.ownership.is_some()
            || self.flights.contains_key(&decision.id)
        {
            bail!("stored agent state does not match the queue");
        }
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

    fn complete_stop(&mut self, mut agent: Agent) -> Result<()> {
        let intent = agent.stop_intent.take().context("no stop record")?;
        let id = agent.id.clone();
        if let Err(err) = self.record_agent_history(&agent) {
            eprintln!("vivarium: cannot retain agent history: {err}");
        }
        agent.ownership = None;
        self.change(agent, intent.state, &intent.reason, intent.checkpoint)?;
        self.metrics.remove(&id);
        self.observations.remove(&id);
        self.forget_controls(&id);
        self.stop_retry.remove(&id);
        self.checkpoint_holds.remove(&id);
        if intent.state == AgentState::Evicted {
            self.admission.evict(&id);
        } else {
            self.admission.finish(&id);
        }
        Ok(())
    }

    fn observe_unverified(
        &mut self,
        mut agent: Agent,
        exited: bool,
        exit_code: Metric<i32>,
    ) -> Result<()> {
        self.monitored.remove(&agent.id);
        self.admission.update_usage(&agent.id, Metric::Unavailable);
        if exited {
            if agent.stop_intent.is_some() {
                return self.complete_stop(agent);
            }
            let id = agent.id.clone();
            let (state, reason) = if matches!(exit_code, Metric::Value(code) if code != 0) {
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
            if let Err(err) = self.record_agent_history(&agent) {
                eprintln!("vivarium: cannot retain agent history: {err}");
            }
            agent.ownership = None;
            self.change(agent, state, reason, None)?;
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

    fn resume(&mut self, id: &AgentId) -> Result<AgentView> {
        let mut agent = self.get(id)?;
        if agent.state == AgentState::Starting {
            return Ok(self.view(&agent));
        }
        if self.flights.contains_key(id) {
            bail!("agent already has pending work");
        }
        if agent.ownership.is_some() {
            bail!("cannot resume: a run record still exists");
        }
        if !agent.state.treatment().requires_admission {
            anyhow::ensure!(self.workers.lifecycle_available(), Busy);
            self.next_generation(id);
            agent.stop_intent = None;
            self.change(agent.clone(), AgentState::Queued, "user_resume", None)?;
            self.enqueue(&agent)?;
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
            memory_mb: sample.map_or(Metric::Unavailable, |m| {
                Metric::Value(m.sample.memory_current / MB)
            }),
            memory_peak_mb: sample.map_or(Metric::Unavailable, |m| mb(m.sample.memory_peak)),
            cpu_percent: sample.map_or(Metric::Unavailable, |m| m.cpu_percent),
            processes: sample.map_or(Metric::Unavailable, |m| m.sample.pids),
            pressure: self.pressure_label.clone(),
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
