use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::RecvTimeoutError,
    Arc, Mutex,
};

use vivarium_core::pressure::Action;

use super::enforce::{Monitor, PressureWork};
use super::*;

const MONITOR_WORKERS: usize = 2;
const COMPLETION_INTERVAL: Duration = Duration::from_millis(20);
type Task<B> = Box<dyn FnOnce(&B) -> Completion + Send>;
type Response = Result<Reply, RpcError>;
type Responder = mpsc::Sender<Response>;

pub(super) struct Workers<B> {
    jobs: mpsc::Sender<Task<B>>,
    monitor: mpsc::Sender<Task<B>>,
    completions: mpsc::Receiver<Completion>,
    pending: usize,
}

enum Completion {
    Run(Run, Responder, Result<(PathBuf, Box<Config>)>),
    Build {
        client: u64,
        generation: u64,
        ownership: Box<OwnershipRecord>,
        result: Result<Option<BuildCgroup>>,
    },
    Agent(AgentId, u64, Box<Outcome>),
}

enum Outcome {
    Launch(Result<()>, Option<OwnershipRecord>, Ownership),
    Stop(Result<()>),
    Evict(Result<u64>),
    Restore(Result<u64>),
    Monitor(Monitor),
    Pressure(Vec<(Action, Result<()>)>),
}

enum Ownership {
    Verified,
    Exited(Metric<i32>),
    Unknown,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Work {
    Launch,
    Stop,
    Evict,
    Restore,
    Monitor,
    Pressure,
}

pub(super) struct Flight {
    generation: u64,
    superseded: Option<u64>,
    cancel: Arc<AtomicBool>,
    pub(super) kind: Work,
    replies: Vec<Responder>,
    waiting_calls: Vec<(u64, String, Value, Responder)>,
}

impl<B: Backend> Workers<B> {
    pub(super) fn new(backend: Arc<B>, workers: usize) -> Result<Self> {
        let (complete, completions) = mpsc::channel();
        let jobs = Self::pool("lifecycle", workers, &backend, &complete)?;
        let monitor = Self::pool("monitor", MONITOR_WORKERS, &backend, &complete)?;
        Ok(Self {
            jobs,
            monitor,
            completions,
            pending: 0,
        })
    }

    fn pool(
        name: &str,
        count: usize,
        backend: &Arc<B>,
        complete: &mpsc::Sender<Completion>,
    ) -> Result<mpsc::Sender<Task<B>>> {
        let (jobs, queue) = mpsc::channel::<Task<B>>();
        let queue = Arc::new(Mutex::new(queue));
        for index in 0..count {
            let (queue, complete, backend) = (queue.clone(), complete.clone(), backend.clone());
            std::thread::Builder::new()
                .name(format!("vivarium-{name}-{index}"))
                .spawn(move || loop {
                    let task = queue.lock().expect("worker queue poisoned").recv();
                    let Ok(task) = task else { break };
                    if complete.send(task(&backend)).is_err() {
                        break;
                    }
                })?;
        }
        Ok(jobs)
    }

    fn submit(&mut self, task: Task<B>, monitoring: bool) -> Result<()> {
        let queue = if monitoring {
            &self.monitor
        } else {
            &self.jobs
        };
        queue
            .send(task)
            .map_err(|_| anyhow!("workers unavailable"))?;
        self.pending += 1;
        Ok(())
    }

    fn timeout(&self, until_tick: Duration) -> Duration {
        if self.pending != 0 {
            until_tick.min(COMPLETION_INTERVAL)
        } else {
            until_tick
        }
    }
}

impl<B: Backend> Engine<B> {
    pub(super) fn prepare_gate_build(
        &mut self,
        client: u64,
        generation: u64,
        ownership: OwnershipRecord,
        launcher: u32,
    ) -> Result<()> {
        self.workers.submit(
            Box::new(move |backend| {
                let result = backend
                    .prepare_build(&ownership, launcher)
                    .context("cannot prepare the owned build cgroup");
                Completion::Build {
                    client,
                    generation,
                    ownership: Box::new(ownership),
                    result,
                }
            }),
            false,
        )
    }

    pub(super) fn schedule(&mut self, messages: mpsc::Receiver<Message>) {
        let mut next = Duration::ZERO;
        loop {
            self.scheduler_step(&mut next, self.start.elapsed());
            let timeout = self
                .workers
                .timeout(next.saturating_sub(self.start.elapsed()));
            match messages.recv_timeout(timeout) {
                Ok(Message::Request {
                    client,
                    method,
                    params,
                    reply,
                }) => {
                    self.dispatch(client, &method, params, reply);
                }
                Ok(Message::Events { after, reply }) => {
                    let _ = reply.send(self.store.events(after));
                }
                Ok(Message::Disconnect(client)) => self.disconnect(client),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    }

    pub(super) fn scheduler_step(&mut self, next: &mut Duration, now: Duration) {
        self.drain_work();
        if now >= *next {
            *next = now + SAMPLE_INTERVAL;
            if self.tick_at(now).is_err() {
                eprintln!("vivarium: scheduler update failed");
            }
        }
    }

    pub(super) fn dispatch(&mut self, client: u64, method: &str, params: Value, reply: Responder) {
        // A workload can open its gate connection immediately after exec,
        // before the launch worker has handed the verified run back to us.
        let target = match method {
            "gate.acquire" => params.get("agent"),
            "event" | "attach" => params.get("id"),
            _ => None,
        }
        .and_then(Value::as_str);
        if let Some(flight) = target.and_then(|id| self.flights.get_mut(&AgentId(id.to_owned()))) {
            if flight.kind == Work::Launch {
                flight
                    .waiting_calls
                    .push((client, method.to_owned(), params, reply));
                return;
            }
        }
        let result = match method {
            "run" => parse(params).and_then(|run: Run| {
                let config_path = self.paths.config.clone();
                let reply = reply.clone();
                self.workers
                    .submit(
                        Box::new(move |_| {
                            let result = (|| {
                                let repo = repository(&run.repo)?;
                                let config = load_config(&config_path, Some(&repo))
                                    .context("cannot read the repository config")?;
                                Ok((repo, Box::new(config)))
                            })();
                            Completion::Run(run, reply, result)
                        }),
                        false,
                    )
                    .map_err(public_error)
            }),
            "resume" => parse(params).and_then(|ById { id }| {
                self.resume(&id)
                    .map(|view| self.launch_reply(view, reply.clone()))
                    .map_err(public_error)
            }),
            "stop" => parse(params).and_then(|ById { id }| {
                self.request_stop(&id, reply.clone()).map_err(public_error)
            }),
            "restore" => parse(params).and_then(|Restore { id, cp }| {
                self.start_restore(&id, cp, reply.clone())
                    .map_err(public_error)
            }),
            _ => {
                let _ = reply.send(self.handle(client, method, params));
                return;
            }
        };
        if let Err(err) = result {
            let _ = reply.send(Err(err));
        }
    }

    fn launch_reply(&mut self, view: AgentView, reply: Responder) {
        match self.flights.get_mut(&view.id) {
            Some(flight) if flight.kind == Work::Launch && flight.superseded.is_none() => {
                flight.replies.push(reply);
            }
            _ => {
                let _ = reply.send(Ok(Reply::Value(json!(view))));
            }
        }
    }

    pub(super) fn drain_work(&mut self) {
        for _ in 0..32 {
            let Ok(completion) = self.workers.completions.try_recv() else {
                break;
            };
            self.receive_work(completion);
        }
    }

    #[cfg(test)]
    pub(super) fn await_work(&mut self) {
        while self.workers.pending != 0 {
            let completion = self
                .workers
                .completions
                .recv_timeout(Duration::from_secs(10))
                .expect("worker completion");
            self.receive_work(completion);
        }
    }

    fn receive_work(&mut self, completion: Completion) {
        self.workers.pending -= 1;
        match completion {
            Completion::Run(run, reply, result) => {
                match result.and_then(|(repo, config)| self.run(run, repo, *config)) {
                    Ok(view) => self.launch_reply(view, reply),
                    Err(err) => {
                        let _ = reply.send(Err(public_error(err)));
                    }
                }
            }
            Completion::Build {
                client,
                generation,
                ownership,
                result,
            } => {
                self.finish_gate_preparation(client, generation, &ownership, result);
            }
            Completion::Agent(id, generation, result) => {
                if let Err(err) = self.complete_work(&id, generation, *result) {
                    eprintln!("vivarium: {err}");
                }
            }
        }
    }

    pub(super) fn next_generation(&mut self, id: &AgentId) -> u64 {
        let generation = self.generations.entry(id.clone()).or_default();
        *generation += 1;
        *generation
    }

    fn submit(
        &mut self,
        id: AgentId,
        kind: Work,
        task: impl FnOnce(&B, &AtomicBool) -> Outcome + Send + 'static,
    ) -> Result<&mut Flight> {
        anyhow::ensure!(
            !self.flights.contains_key(&id),
            "agent already has pending work"
        );
        let generation = self.next_generation(&id);
        let cancel = Arc::new(AtomicBool::new(false));
        let (token, target) = (cancel.clone(), id.clone());
        self.workers.submit(
            Box::new(move |backend| {
                let result = task(backend, &token);
                Completion::Agent(target, generation, Box::new(result))
            }),
            matches!(kind, Work::Monitor | Work::Pressure),
        )?;
        Ok(self.flights.entry(id).or_insert(Flight {
            generation,
            superseded: None,
            cancel,
            kind,
            replies: Vec::new(),
            waiting_calls: Vec::new(),
        }))
    }

    pub(super) fn start_launch(&mut self, agent: Agent) -> Result<()> {
        let id = agent.id.clone();
        let paths = self.paths.clone();
        let background = agent.priority == Priority::Background;
        let limits = Limits {
            memory_max: Some(agent.memory_max),
            cpu_weight: background.then_some(self.cpu_weight).flatten(),
            cpu_max: background.then_some(self.cpu_max).flatten(),
            ..Limits::default()
        };
        self.change(agent.clone(), AgentState::Starting, "launching", None)?;
        self.submit(id, Work::Launch, move |backend, token| {
            let mut persisted = None;
            let result = launch(backend, &paths, &agent, &limits, token, &mut persisted);
            let ownership = persisted.as_ref().map_or(Ownership::Unknown, |record| {
                if verify(backend, record).is_ok() {
                    Ownership::Verified
                } else if backend.exited(record).unwrap_or(false) {
                    Ownership::Exited(backend.exit_code(record))
                } else {
                    Ownership::Unknown
                }
            });
            Outcome::Launch(result, persisted, ownership)
        })?;
        Ok(())
    }

    fn request_stop(&mut self, id: &AgentId, reply: Responder) -> Result<()> {
        let mut agent = self.get(id)?;
        let intent = StopIntent {
            state: AgentState::Done,
            reason: "user_stop".into(),
            checkpoint: None,
        };
        if let Some(flight) = self.flights.get(id) {
            match flight.kind {
                Work::Launch | Work::Evict | Work::Monitor | Work::Pressure
                    if flight.superseded.is_none() =>
                {
                    if flight.kind == Work::Launch {
                        self.store.cancel_launch(id, &intent)?;
                        agent.stop_intent = Some(intent);
                        self.agents.insert(id.clone(), agent);
                    } else {
                        agent.stop_intent = Some(intent);
                        self.put(agent, None)?;
                    }
                    let generation = self.next_generation(id);
                    let flight = self.flights.get_mut(id).expect("pending work");
                    flight.cancel.store(true, Ordering::Release);
                    flight.superseded = Some(flight.generation);
                    flight.generation = generation;
                }
                Work::Restore => bail!("wait for the restore to finish"),
                _ => {}
            }
            self.flights
                .get_mut(id)
                .expect("pending work")
                .replies
                .push(reply);
        } else if agent.ownership.is_some() {
            agent.stop_intent = Some(intent);
            self.put(agent.clone(), None)?;
            self.start_stop(agent)?.replies.push(reply);
        } else {
            if agent.state != AgentState::Done {
                self.next_generation(id);
                self.change(agent, AgentState::Done, "user_stop", None)?;
                self.admission.cancel(id);
            } else {
                remove_shims(&self.paths.runtime, id)?;
            }
            let _ = reply.send(self.agent_response(id));
        }
        Ok(())
    }

    pub(super) fn start_stop(&mut self, agent: Agent) -> Result<&mut Flight> {
        let record = agent.ownership.context("no ownership record")?;
        self.submit(agent.id, Work::Stop, move |backend, token| {
            Outcome::Stop((|| {
                check_cancelled(token)?;
                if let Err(err) = verify(backend, &record) {
                    if backend.exited(&record).unwrap_or(false) {
                        return Ok(());
                    }
                    return Err(err);
                }
                let left = backend
                    .platform()
                    .terminate(&record.agent, TERM_GRACE)
                    .context("cannot stop the agent")?;
                anyhow::ensure!(left == 0, "processes remain after stop");
                Ok(())
            })())
        })
    }

    pub(super) fn start_eviction(&mut self, id: &AgentId) -> Result<()> {
        let agent = self.get(id)?;
        anyhow::ensure!(agent.stop_intent.is_none(), "agent is already stopping");
        let paths = self.paths.clone();
        let record = agent.ownership.context("no ownership record")?;
        self.submit(id.clone(), Work::Evict, move |backend, token| {
            Outcome::Evict((|| {
                check_cancelled(token)?;
                verify(backend, &record)?;
                let platform = backend.platform();
                if platform.capabilities().cgroup_freeze
                    && !platform
                        .pressure_controls(&record.agent)
                        .is_ok_and(|controls| {
                            controls.children_frozen == Metric::Value((false, false))
                        })
                {
                    platform.freeze_children(&record.agent, false)?;
                }
                let config = load_config(&paths.config, Some(&agent.repo))?;
                check_cancelled(token)?;
                let cp = backend.snapshot(&record, &config.worktree.copy_untracked)?;
                Store::connect(&paths.state.join("vivarium.sqlite3"))?.snapshot(
                    &record.agent,
                    cp,
                    &timestamp(),
                )?;
                Ok(cp)
            })())
        })?;
        Ok(())
    }

    pub(super) fn start_monitor(&mut self, agent: Agent) -> Result<()> {
        let record = agent.ownership.context("no ownership record")?;
        let read_controls = !self.control_status.contains_key(&agent.id)
            && (self.caps.delegated_memory
                || self.caps.delegated_cpu
                || self.caps.delegated_io
                || self.caps.cgroup_freeze);
        self.submit(agent.id, Work::Monitor, move |backend, token| {
            Outcome::Monitor(Monitor::read(backend, &record, read_controls, token))
        })?;
        Ok(())
    }

    pub(super) fn start_pressure(&mut self, id: &AgentId, actions: Vec<Action>) -> Result<()> {
        let agent = self.get(id)?;
        let record = agent.ownership.context("no ownership record")?;
        let memory_blocked = self.memory_blocked.clone();
        self.submit(id.clone(), Work::Pressure, move |backend, token| {
            Outcome::Pressure(
                PressureWork {
                    backend,
                    record: &record,
                    memory_max: agent.memory_max,
                    memory_blocked: &memory_blocked,
                    token,
                }
                .apply(actions),
            )
        })?;
        Ok(())
    }

    fn start_restore(&mut self, id: &AgentId, cp: u64, reply: Responder) -> Result<()> {
        let agent = self.get(id)?;
        anyhow::ensure!(
            agent.ownership.is_none() && agent.state != AgentState::Starting,
            "stop the agent before restoring"
        );
        let worktree = agent.worktree.context("no worktree")?;
        anyhow::ensure!(self.store.has_snapshot(id, cp)?, "checkpoint not found");
        let paths = self.paths.clone();
        let target = id.clone();
        self.submit(id.clone(), Work::Restore, move |backend, token| {
            Outcome::Restore((|| {
                check_cancelled(token)?;
                let config = load_config(&paths.config, Some(&agent.repo))?;
                let store = Store::connect(&paths.state.join("vivarium.sqlite3"))?;
                backend
                    .restore(
                        &worktree,
                        &target,
                        cp,
                        &config.worktree.copy_untracked,
                        |saved| store.snapshot(&target, saved, &timestamp()),
                    )
                    .context("failed to restore the checkpoint")
            })())
        })?
        .replies
        .push(reply);
        Ok(())
    }

    fn agent_response(&self, id: &AgentId) -> Response {
        self.get(id)
            .map(|agent| Reply::Value(json!(self.view(&agent))))
            .map_err(public_error)
    }

    fn complete_work(&mut self, id: &AgentId, generation: u64, outcome: Outcome) -> Result<()> {
        let Some(flight) = self.flights.get(id) else {
            return Ok(());
        };
        if generation != flight.generation && Some(generation) != flight.superseded {
            return Ok(());
        }
        let kind = match outcome {
            Outcome::Launch(..) => Work::Launch,
            Outcome::Stop(_) => Work::Stop,
            Outcome::Evict(_) => Work::Evict,
            Outcome::Restore(_) => Work::Restore,
            Outcome::Monitor(_) => Work::Monitor,
            Outcome::Pressure(_) => Work::Pressure,
        };
        anyhow::ensure!(
            flight.kind == kind,
            "completion does not match the pending operation"
        );
        let mut flight = self.flights.remove(id).expect("pending work");
        let result = self.apply_completion(id, &mut flight, outcome);
        if let Err(err) = &result {
            if kind == Work::Evict && flight.superseded.is_none() {
                self.pressure_outcome(Action::Evict(id.clone()), Err(anyhow!("{err}")));
            }
        }
        for reply in flight.replies {
            let response = match &result {
                Ok(Some(saved)) => Ok(Reply::Value(json!({"saved": saved}))),
                Ok(None) => self.agent_response(id),
                Err(err) => Err(RpcError::domain(err.to_string())),
            };
            let _ = reply.send(response);
        }
        for (client, method, params, reply) in flight.waiting_calls {
            let response = if flight.superseded.is_some() {
                Err(RpcError::domain("agent launch was cancelled"))
            } else {
                self.handle(client, &method, params)
            };
            let _ = reply.send(response);
        }
        result.map(|_| ())
    }

    fn apply_completion(
        &mut self,
        id: &AgentId,
        flight: &mut Flight,
        outcome: Outcome,
    ) -> Result<Option<u64>> {
        let current = self.get(id)?;
        let durable = self.store.agent(id)?;
        anyhow::ensure!(
            current.state == durable.state
                && current.stop_intent == durable.stop_intent
                && (flight.kind == Work::Launch || current.ownership == durable.ownership),
            "agent changed during background work"
        );
        let mut agent = if flight.kind == Work::Launch {
            durable
        } else {
            current
        };
        match outcome {
            Outcome::Launch(result, persisted, ownership) => {
                anyhow::ensure!(
                    agent.state == AgentState::Starting,
                    "agent is no longer starting"
                );
                self.agents.insert(id.clone(), agent.clone());
                anyhow::ensure!(
                    agent.ownership == persisted,
                    "persisted launch identity changed"
                );
                if let Ownership::Exited(exit_code) = ownership {
                    if result.is_ok() {
                        self.observe_unverified(agent, true, exit_code)?;
                        return Ok(None);
                    }
                    agent.ownership = None;
                }
                if agent.stop_intent.is_some() {
                    if agent.ownership.is_some() {
                        // Even a cancelled launch may have opened the pane gate.
                        let stop = self.start_stop(agent)?;
                        stop.replies.append(&mut flight.replies);
                    } else {
                        self.complete_stop(agent)?;
                    }
                } else if result.is_ok() && matches!(ownership, Ownership::Verified) {
                    self.change(agent.clone(), AgentState::Running, "admitted", None)?;
                    agent.state = AgentState::Running;
                    self.start_monitor(agent)?;
                } else {
                    let no_workload = agent.ownership.is_none();
                    let reason = if result.is_err() || no_workload {
                        "launch_failed"
                    } else {
                        "ownership_unverified"
                    };
                    self.change(agent, AgentState::Error, reason, None)?;
                    if no_workload {
                        self.admission.finish(id);
                    }
                    result?;
                }
            }
            Outcome::Stop(result) => {
                if result.is_err() {
                    let now = self.start.elapsed();
                    let delay = self
                        .stop_retry
                        .get(id)
                        .map_or(SAMPLE_INTERVAL, |(_, delay)| {
                            (*delay * 2).min(Duration::from_secs(8))
                        });
                    self.stop_retry
                        .insert(id.clone(), (now.saturating_add(delay), delay));
                }
                if agent
                    .stop_intent
                    .as_ref()
                    .is_some_and(|intent| intent.state == AgentState::Evicted)
                {
                    self.pressure_outcome(
                        Action::Evict(id.clone()),
                        result.as_ref().map(|_| ()).map_err(|err| anyhow!("{err}")),
                    );
                }
                result?;
                self.complete_stop(agent)?;
            }
            Outcome::Evict(result) => {
                if agent.stop_intent.is_none() {
                    let cp = result?;
                    anyhow::ensure!(
                        self.store.has_snapshot(id, cp)?,
                        "missing eviction snapshot"
                    );
                    agent.stop_intent = Some(StopIntent {
                        state: AgentState::Evicted,
                        reason: "memory_pressure".into(),
                        checkpoint: Some(cp),
                    });
                    self.put(agent.clone(), None)?;
                }
                self.start_stop(agent)?.replies.append(&mut flight.replies);
            }
            Outcome::Monitor(monitor) => {
                if agent.stop_intent.is_some() {
                    self.start_stop(agent)?.replies.append(&mut flight.replies);
                } else {
                    self.apply_monitor(agent, monitor)?;
                }
            }
            Outcome::Pressure(outcomes) => {
                if agent.stop_intent.is_some() {
                    self.start_stop(agent)?.replies.append(&mut flight.replies);
                } else {
                    self.commit_pressure(agent, outcomes);
                }
            }
            Outcome::Restore(result) => {
                let saved = result?;
                let state = agent.state;
                self.change(agent, state, "checkpoint_restored", Some(saved))?;
                return Ok(Some(saved));
            }
        }
        Ok(None)
    }
}

pub(super) fn check_cancelled(token: &AtomicBool) -> Result<()> {
    anyhow::ensure!(!token.load(Ordering::Acquire), "operation cancelled");
    Ok(())
}

pub(super) fn verify<B: Backend>(backend: &B, record: &OwnershipRecord) -> Result<()> {
    backend
        .verify(record)
        .context("cannot verify agent ownership")?;
    backend
        .register(record)
        .context("cannot register agent ownership")
}

fn launch<B: Backend>(
    backend: &B,
    paths: &Paths,
    agent: &Agent,
    limits: &Limits,
    token: &AtomicBool,
    persisted: &mut Option<OwnershipRecord>,
) -> Result<()> {
    check_cancelled(token)?;
    let config = load_config(&paths.config, Some(&agent.repo))?;
    let provider = config
        .agents
        .get(&agent.provider)
        .context("no config for this agent")?;
    let store = Store::connect(&paths.state.join("vivarium.sqlite3"))?;
    let worktree = match &agent.worktree {
        Some(worktree) => worktree.clone(),
        None => {
            let worktree = backend
                .create_worktree(&agent.repo, &agent.id, &config.worktree.copy_untracked)
                .context("cannot create the worktree")?;
            store.prepare_launch(&agent.id, &worktree, None)?;
            worktree
        }
    };
    check_cancelled(token)?;
    let (shim_dir, argv) =
        prepare_command(&paths.runtime, &worktree, &agent.id, &config, provider)?;
    check_cancelled(token)?;
    backend
        .launch(
            &Launch {
                id: &agent.id,
                worktree: &worktree,
                argv: &argv,
                shim_dir: &shim_dir,
                limits,
            },
            |record| {
                check_cancelled(token)?;
                anyhow::ensure!(
                    record.agent == agent.id && record.worktree == worktree,
                    "unexpected launch identity"
                );
                store.prepare_launch(&agent.id, &worktree, Some(record))?;
                *persisted = Some(record.clone());
                check_cancelled(token)
            },
        )
        .context("failed to start the agent")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_completion_cannot_replace_current_launch() {
        let dir = tempfile::TempDir::new().unwrap();
        let (mut engine, _, id, release) = super::super::tests::blocked_launch(&dir);
        let generation = engine.flights[&id].generation;
        engine
            .complete_work(
                &id,
                generation - 1,
                Outcome::Launch(
                    Err(anyhow!("stale launch failure")),
                    None,
                    Ownership::Unknown,
                ),
            )
            .unwrap();
        assert_eq!(engine.flights[&id].generation, generation);
        assert_eq!(engine.get(&id).unwrap().state, AgentState::Starting);
        assert!(engine.store.agent(&id).unwrap().ownership.is_some());
        release.send(()).unwrap();
        engine.await_work();
        assert_eq!(engine.get(&id).unwrap().state, AgentState::Running);
    }
}
