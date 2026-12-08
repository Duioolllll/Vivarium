mod detect;
mod enforce;
mod gating;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use chrono::{Local, SecondsFormat};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use vivarium_core::admission::{Admission, Decision, Job};
use vivarium_core::config::{Config, MB};
use vivarium_core::gate::BuildGate;
use vivarium_core::history::{CommandSignature, History};
use vivarium_core::pressure::PressureController;
use vivarium_core::{
    AgentId, AgentState, Capabilities, CgroupUsage, Event, HostMemory, Limits, Metric,
    OwnershipRecord, Platform, Priority,
};

use crate::integration::{
    codex_notify, executable, install_shims, load_config, remove_shims, Paths,
};
use crate::rpc::{Message, Reply, RpcError, Socket};
use crate::store::{Agent, StopIntent, Store, Throttle};

const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
const TERM_GRACE: Duration = Duration::from_secs(2);
const UNKNOWN_MEMORY: HostMemory = HostMemory {
    total: 0,
    available: 0,
    swap_total: 0,
    swap_free: 0,
};

/// Host operations beyond the resource-control methods shared in `Platform`.
/// The executable supplies this adapter at its platform boundary.
pub trait Backend: Send + 'static {
    fn platform(&self) -> &dyn Platform;
    fn create_worktree(&self, repo: &Path, id: &AgentId, copy: &[String]) -> Result<PathBuf>;
    /// Persist the checked ownership record before releasing the workload.
    fn launch(
        &self,
        spec: &Launch<'_>,
        persist: impl FnOnce(&OwnershipRecord) -> Result<()>,
    ) -> Result<OwnershipRecord>;
    fn verify(&self, record: &OwnershipRecord) -> Result<()>;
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
            .spawn(move || {
                let mut next = Instant::now();
                loop {
                    let now = Instant::now();
                    if now >= next {
                        next = now + SAMPLE_INTERVAL;
                        if engine.tick().is_err() {
                            eprintln!("vivarium: scheduler update failed");
                        }
                    }
                    match messages.recv_timeout(next.saturating_duration_since(Instant::now())) {
                        Ok(Message::Request {
                            client,
                            method,
                            params,
                            reply,
                        }) => {
                            let _ = reply.send(engine.handle(client, &method, params));
                        }
                        Ok(Message::Events { after, reply }) => {
                            let _ = reply.send(engine.store.events(after));
                        }
                        Ok(Message::Disconnect(client)) => engine.disconnect(client),
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
            })?;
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
    backend: B,
    paths: Paths,
    store: Store,
    agents: BTreeMap<AgentId, Agent>,
    admission: Admission,
    gate: BuildGate,
    tickets: HashMap<u64, gating::Ticket>,
    pressure: PressureController,
    pressure_label: Option<String>,
    cpu_weight: Option<u32>,
    cpu_max: Option<(u64, u64)>,
    io_weight: Option<u32>,
    metrics: HashMap<AgentId, LiveMetrics>,
    observations: HashMap<AgentId, detect::Observation>,
    start: Instant,
    caps: Capabilities,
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
        let cores = std::thread::available_parallelism().map_or(1, |cores| cores.get());
        let mut engine = Self {
            caps: backend.platform().capabilities(),
            backend,
            paths,
            store,
            admission: Admission::new(config.admission),
            gate: BuildGate::new(&config.gate.build, cores),
            pressure: PressureController::new(&config, cores),
            agents: BTreeMap::new(),
            tickets: HashMap::new(),
            metrics: HashMap::new(),
            observations: HashMap::new(),
            pressure_label: None,
            cpu_weight: None,
            cpu_max: None,
            io_weight: None,
            start: Instant::now(),
        };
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
            }
            self.agents.insert(agent.id.clone(), agent.clone());
        }
        for agent in agents
            .iter()
            .filter(|agent| agent.ownership.is_some())
            .cloned()
        {
            let record = agent.ownership.as_ref().expect("owned agent");
            if self
                .backend
                .verify(record)
                .and_then(|()| self.backend.register(record))
                .is_ok()
            {
                if agent.stop_intent.is_some() {
                    let mut target = agent;
                    let _ = self.finish_stop(&mut target);
                } else if agent.state == AgentState::Gated {
                    self.change(agent, AgentState::Running, "daemon_recovered", None)?;
                } else if agent.state.treatment().requires_admission {
                    self.change(agent, AgentState::Running, "launch_recovered", None)?;
                } else if agent.state == AgentState::Error {
                    let (state, reason) = agent.verified_state("ownership_reverified");
                    self.change(agent, state, reason, None)?;
                }
            } else {
                self.observe_unverified(agent)?;
            }
        }
        for agent in agents {
            if agent.ownership.is_none() && agent.state.treatment().requires_admission {
                // A queued launch error is persisted by apply_admission. Keep
                // recovering the other agents if the workload fails to start.
                if let Err(err) = self.enqueue(&agent) {
                    let current = self.get(&agent.id)?;
                    if current.state != AgentState::Error {
                        return Err(err);
                    }
                }
            }
        }
        Ok(())
    }

    fn handle(&mut self, client: u64, method: &str, params: Value) -> Result<Reply, RpcError> {
        let value = match method {
            "run" => {
                let run = parse(params)?;
                json!(self.run(run).map_err(public_error)?)
            }
            "ls" | "top" => json!(self
                .agents
                .values()
                .map(|agent| self.view(agent))
                .collect::<Vec<_>>()),
            "stop" => {
                let ById { id } = parse(params)?;
                json!(self.stop(&id).map_err(public_error)?)
            }
            "resume" => {
                let ById { id } = parse(params)?;
                json!(self.resume(&id).map_err(public_error)?)
            }
            "restore" => {
                let Restore { id, cp } = parse(params)?;
                json!({"saved":self.restore(&id, cp).map_err(public_error)?})
            }
            "attach" => {
                let Attach { id, tty, term } = parse(params)?;
                return self.attach(&id, tty, &term).map_err(public_error);
            }
            "event" => {
                let Hook { id, kind } = parse(params)?;
                self.hook(&id, &kind).map_err(public_error)?;
                json!({"ok":true})
            }
            "events.follow" => {
                let Follow { after } = parse(params)?;
                return Ok(Reply::Follow(after.max(0)));
            }
            "gate.acquire" => self.acquire(client, parse(params)?).map_err(public_error)?,
            "gate.poll" => self.poll_gate(client).map_err(public_error)?,
            "gate.finish" => {
                self.finish_gate(client, parse(params)?)
                    .map_err(public_error)?;
                json!({"ok":true})
            }
            "doctor" => json!({
                "platform": self.caps,
                "tmux": executable("tmux".as_ref()),
                "git": executable("git".as_ref()),
                "control": if self.caps.delegated_memory { "cgroup-v2" } else { "process-group" },
            }),
            _ => return Err(RpcError::new(-32601, "Method not found")),
        };
        Ok(Reply::Value(value))
    }

    fn get(&self, id: &AgentId) -> Result<Agent> {
        self.agents
            .get(id)
            .cloned()
            .context("agent not found")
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
        if ended && remove_shims(&self.paths.runtime, &id).is_err() {
            eprintln!("vivarium: cannot remove PATH shims for {id}");
        }
        Ok(())
    }

    fn estimate(&self, signature: &CommandSignature, default: u64) -> Result<u64> {
        let mut history = History::default();
        for sample in self.store.samples(&signature_string(signature)?)? {
            history.record(
                signature.clone(),
                Metric::Value(sample.peak_bytes),
                Metric::Value(sample.cpu_usec),
            );
        }
        Ok(history.estimate(signature, default).memory_bytes)
    }

    fn run(&mut self, run: Run) -> Result<AgentView> {
        let repo = repository(&run.repo)?;
        let config = load_config(&self.paths.config, Some(&repo))
            .context("cannot read the repository config")?;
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
        let estimate = self.estimate(&signature, config.admission.default_estimate_mb * MB)?;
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
        if decision.admitted() {
            self.apply_admission(decision)?;
        }
        Ok(())
    }

    fn apply_admission(&mut self, decision: Decision) -> Result<()> {
        let mut agent = self.get(&decision.id)?;
        if !agent.state.treatment().requires_admission || agent.ownership.is_some() {
            self.admission.finish(&decision.id);
            bail!("stored agent state does not match the queue");
        }
        let config = load_config(&self.paths.config, Some(&agent.repo));
        let launch = config.and_then(|config| self.launch(&mut agent, &config));
        match launch {
            Ok(record) => {
                agent.ownership = Some(record.clone());
                self.change(agent.clone(), AgentState::Running, "admitted", None)?;
                if self
                    .backend
                    .verify(&record)
                    .and_then(|()| self.backend.register(&record))
                    .is_err()
                {
                    self.change(agent, AgentState::Error, "ownership_unverified", None)?;
                } else if agent.priority == Priority::Background && self.io_weight.is_some() {
                    let _ = self.backend.set_io_weight(&record, self.io_weight);
                }
            }
            Err(err) => {
                let mut agent = self.get(&decision.id)?;
                // An error after registration can leave a running workload.
                // Keep accounting for it until the backend can confirm exit.
                if agent
                    .ownership
                    .as_ref()
                    .is_some_and(|record| self.backend.exited(record).unwrap_or(false))
                {
                    agent.ownership = None;
                }
                let no_workload = agent.ownership.is_none();
                self.change(agent, AgentState::Error, "launch_failed", None)?;
                if no_workload {
                    self.admission.finish(&decision.id);
                }
                return Err(err);
            }
        }
        Ok(())
    }

    fn launch(&mut self, agent: &mut Agent, config: &Config) -> Result<OwnershipRecord> {
        let provider = config
            .agents
            .get(&agent.provider)
            .context("no config for this agent")?;
        if agent.worktree.is_none() {
            let worktree = self
                .backend
                .create_worktree(&agent.repo, &agent.id, &config.worktree.copy_untracked)
                .context("cannot create the worktree")?;
            agent.worktree = Some(worktree);
            self.put(agent.clone(), None)?;
        }
        let worktree = agent.worktree.as_ref().expect("worktree was prepared");
        let cli = std::env::current_exe()?;
        let shim_dir = install_shims(&self.paths.runtime, &agent.id, &cli, config)
            .context("cannot install PATH shims")?;
        let mut argv = vec![provider.cmd.clone()];
        if provider.hooks.as_deref() == Some("codex-notify") {
            let setting =
                codex_notify(worktree, &cli, &agent.id).context("cannot configure the Codex hook")?;
            argv.extend(["-c".into(), setting]);
        }
        let background = agent.priority == Priority::Background;
        let limits = Limits {
            memory_max: Some(agent.memory_max),
            cpu_weight: if background { self.cpu_weight } else { None },
            cpu_max: if background { self.cpu_max } else { None },
            ..Limits::default()
        };
        let mut prepared = agent.clone();
        let store = &mut self.store;
        let agents = &mut self.agents;
        self.backend
            .launch(
                &Launch {
                    id: &agent.id,
                    worktree,
                    argv: &argv,
                    shim_dir: &shim_dir,
                    limits: &limits,
                },
                |record| {
                    prepared.ownership = Some(record.clone());
                    prepared.reason = Some("launch_prepared".into());
                    // This transaction commits before the backend can open the pane gate.
                    store.save(&prepared, None)?;
                    agents.insert(prepared.id.clone(), prepared);
                    Ok(())
                },
            )
            .context("failed to start the agent")
    }

    fn verify<'a>(&self, agent: &'a Agent) -> Result<&'a OwnershipRecord> {
        let record = agent
            .ownership
            .as_ref()
            .context("agent is not running")?;
        self.backend
            .verify(record)
            .context("cannot verify agent ownership")?;
        self.backend
            .register(record)
            .context("cannot register agent ownership")?;
        Ok(record)
    }

    fn stop(&mut self, id: &AgentId) -> Result<AgentView> {
        let mut agent = self.get(id)?;
        if agent.state == AgentState::Done && agent.ownership.is_none() {
            remove_shims(&self.paths.runtime, id)?;
            return Ok(self.view(&agent));
        }
        if agent.ownership.is_some() {
            self.verify(&agent)?;
            agent.stop_intent = Some(StopIntent {
                state: AgentState::Done,
                reason: "user_stop".into(),
                checkpoint: None,
            });
            self.put(agent.clone(), None)?;
            self.finish_stop(&mut agent)?;
        } else {
            self.admission.cancel(id);
            self.change(agent, AgentState::Done, "user_stop", None)?;
        }
        Ok(self.view(&self.get(id)?))
    }

    fn finish_stop(&mut self, agent: &mut Agent) -> Result<()> {
        self.verify(agent)?;
        let left = self
            .backend
            .platform()
            .terminate(&agent.id, TERM_GRACE)
            .context("cannot stop the agent")?;
        if left != 0 {
            bail!("processes remain after stop");
        }
        self.complete_stop(agent.clone())
    }

    fn complete_stop(&mut self, mut agent: Agent) -> Result<()> {
        let intent = agent.stop_intent.take().context("no stop record")?;
        let id = agent.id.clone();
        let _ = self.record_agent_history(&agent);
        agent.ownership = None;
        self.change(agent, intent.state, &intent.reason, intent.checkpoint)?;
        self.metrics.remove(&id);
        self.observations.remove(&id);
        if intent.state == AgentState::Evicted {
            self.admission.evict(&id);
        } else {
            self.admission.finish(&id);
        }
        Ok(())
    }

    fn observe_unverified(&mut self, mut agent: Agent) -> Result<()> {
        if agent
            .ownership
            .as_ref()
            .is_some_and(|record| self.backend.exited(record).unwrap_or(false))
        {
            if agent.stop_intent.is_some() {
                return self.complete_stop(agent);
            }
            let id = agent.id.clone();
            let exit_code = agent
                .ownership
                .as_ref()
                .map_or(Metric::Unavailable, |record| self.backend.exit_code(record));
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
            let _ = self.record_agent_history(&agent);
            agent.ownership = None;
            self.change(agent, state, reason, None)?;
            self.admission.finish(&id);
            self.metrics.remove(&id);
            self.observations.remove(&id);
        } else if agent.reason.as_deref() != Some("ownership_unverified") {
            self.change(agent, AgentState::Error, "ownership_unverified", None)?;
        }
        Ok(())
    }

    fn resume(&mut self, id: &AgentId) -> Result<AgentView> {
        let mut agent = self.get(id)?;
        if agent.ownership.is_some() {
            bail!("cannot resume: a run record still exists");
        }
        if !agent.state.treatment().requires_admission {
            agent.stop_intent = None;
            self.change(agent.clone(), AgentState::Queued, "user_resume", None)?;
            self.enqueue(&agent)?;
        }
        Ok(self.view(&self.get(id)?))
    }

    fn restore(&mut self, id: &AgentId, cp: u64) -> Result<u64> {
        let agent = self.get(id)?;
        if agent.ownership.is_some() {
            bail!("stop the agent before restoring");
        }
        let worktree = agent.worktree.as_ref().context("no worktree")?;
        if !self.store.has_snapshot(id, cp)? {
            bail!("checkpoint not found");
        }
        let config = load_config(&self.paths.config, Some(&agent.repo))?;
        let saved = self
            .backend
            .restore(worktree, id, cp, &config.worktree.copy_untracked, |saved| {
                self.store.snapshot(id, saved, &timestamp())
            })
            .context("failed to restore the checkpoint")?;
        let state = agent.state;
        self.change(agent, state, "checkpoint_restored", Some(saved))?;
        Ok(saved)
    }

    fn attach(&self, id: &AgentId, tty: PathBuf, term: &str) -> Result<Reply> {
        let valid_terminal = tty.parent() == Some(Path::new("/dev/pts"))
            && tty
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()));
        if !valid_terminal || term.is_empty() || term.len() > 128 {
            bail!("run attach from a valid terminal");
        }
        let agent = self.get(id)?;
        let record = self.verify(&agent)?;
        Ok(Reply::Attach(
            Box::new(self.backend.attach(record, term)),
            tty,
        ))
    }

    fn hook(&mut self, id: &AgentId, kind: &str) -> Result<()> {
        let agent = self.get(id)?;
        let (state, reason) = match kind {
            "agent-turn-complete" | "stop" | "idle" => (AgentState::Idle, "agent_turn_complete"),
            "waiting-input" | "notification" => (AgentState::WaitingInput, "agent_waiting_input"),
            "running" => (AgentState::Running, "agent_running"),
            _ => bail!("unsupported agent event"),
        };
        self.verify(&agent)?;
        if agent.stop_intent.is_none()
            && agent.state.treatment().has_live_scope
            && agent.state != AgentState::Throttled
            && agent.state.can_transition_to(state)
        {
            self.change(agent, state, reason, None)?;
            self.trust_hook(id);
        }
        Ok(())
    }

    fn view(&self, agent: &Agent) -> AgentView {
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

fn repository(cwd: &Path) -> Result<PathBuf> {
    let output = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .output()
        .context("git repository not found")?;
    if !output.status.success() {
        bail!("run this inside a git repository");
    }
    let path = std::str::from_utf8(&output.stdout)?.trim_end_matches('\n');
    Ok(Path::new(path).canonicalize()?)
}

fn public_error(err: anyhow::Error) -> RpcError {
    // Return only our caller-facing context. Platform errors can contain private identities.
    RpcError::domain(err.to_string())
}

#[cfg(test)]
mod tests;
