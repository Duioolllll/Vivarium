use std::sync::{
    atomic::{AtomicBool, AtomicU8, Ordering},
    mpsc::{RecvTimeoutError, TrySendError},
    Arc, Mutex,
};

use vivarium_core::pressure::{memory_level, Action, Level};
use vivarium_core::{PlatformError, PsiResource};

use super::enforce::{EndUsage, Monitor, PressureWork};
use super::*;

const MONITOR_WORKERS: usize = 2;
const MONITOR_CAPACITY: usize = 8;
const CONTROL_WORKERS: usize = 2;
// Up to 64 RPC connections, with room for their follow-up build preparation.
const CONTROL_CAPACITY: usize = 128;
const STOP_WORKERS: usize = 2;
const STOP_CAPACITY: usize = 8;
const HISTORY_PENDING_CAPACITY: usize = 256;
const HISTORY_RETRY_LIMIT: u8 = 8;
const HISTORY_RETRY_MAX_DELAY: Duration = Duration::from_secs(60);
const HISTORY_FAILED_RETRY_DELAY: Duration = Duration::from_secs(300);
pub(super) const BUILD_CLEANUP_RETRY_LIMIT: u8 = 8;
pub(super) const BUILD_CLEANUP_RETRY_MAX_DELAY: Duration = Duration::from_secs(60);
pub(super) const BUILD_CLEANUP_FAILED_RETRY_DELAY: Duration = Duration::from_secs(300);
const COMPLETION_INTERVAL: Duration = Duration::from_millis(20);
const SLOW_STEP: Duration = Duration::from_millis(250);
const SLOW_STEP_LOG_INTERVAL: Duration = Duration::from_secs(60);
const CHECKPOINT_FROZEN: u8 = 1;
const CHECKPOINT_MEMORY_HIGH: u8 = 2;
pub(super) const STOP_PREEMPT: Duration = Duration::from_secs(5);
pub(super) const EVICT_SNAPSHOT_DEADLINE: Duration = Duration::from_secs(10);
pub(super) const RESTORE_RETRY_DELAY: Duration = Duration::from_secs(5);
const RESTORE_ERROR: &str = "failed to restore the checkpoint";
pub(super) type Task<B> = Box<dyn FnOnce(&B) -> Completion + Send>;
type Response = Result<Reply, RpcError>;
pub(super) type Responder = mpsc::Sender<Response>;

pub(super) struct Workers<B> {
    lifecycle: Pool<B>,
    monitor: Pool<B>,
    stop: Pool<B>,
    control: Pool<B>,
    completions: mpsc::Receiver<(Lane, Completion)>,
}

struct Pool<B> {
    jobs: mpsc::SyncSender<Task<B>>,
    capacity: usize,
    pending: usize,
}

#[derive(Clone, Copy)]
enum Lane {
    Lifecycle,
    Monitor,
    Stop,
    Control,
}

#[derive(Debug, thiserror::Error)]
#[error("vivarium daemon is busy, retry")]
pub(super) struct Busy;

#[derive(Debug, thiserror::Error)]
#[error("Trusted command or hooks for agent '{0}' changed or were removed. Restore the previous trusted config or start a new agent.")]
struct ProviderChanged(String);

pub(super) fn skip_busy(err: anyhow::Error) -> Result<()> {
    if err.is::<Busy>() {
        Ok(())
    } else {
        Err(err)
    }
}

pub(super) enum Completion {
    Run(Run, Responder, Option<Instant>, Result<Box<PreparedRun>>),
    Build {
        client: u64,
        generation: u64,
        ownership: Box<OwnershipRecord>,
        result: Result<Option<BuildCgroup>>,
    },
    Agent(AgentId, u64, Duration, Box<Outcome>),
    Request(u64, Responder, Result<PreparedRequest>),
    BuildCleanup(BuildCgroup, bool, Result<bool>),
    #[cfg(test)]
    History,
    HistorySaved(HistoryRecord, Result<()>),
    ShimCleanup,
    ExecPrepare {
        peer_pid: Option<u32>,
        request: Box<ExecPrepare>,
        reply: Responder,
        deadline: Option<Instant>,
        prepared: Result<Box<PreparedExec>, RpcError>,
    },
}

#[derive(Clone)]
pub(super) struct HistoryRecord {
    sample_id: String,
    sample: HistorySample,
    attempts: u8,
    retry_at: Duration,
    failed: bool,
}

#[derive(Clone)]
enum HistorySample {
    Legacy {
        repo: PathBuf,
        provider: String,
        sample: crate::store::Sample,
    },
    Finished(i64),
}

pub(super) struct RetryState {
    pub(super) attempts: u8,
    pub(super) retry_at: Duration,
    pub(super) failed: bool,
}

pub(super) struct PreparedRun {
    repo: PathBuf,
    config: Config,
    binary: Option<BinaryIdentity>,
}

pub(super) fn run_binary(run: &Run, repo: &Path, config: &Config) -> Option<BinaryIdentity> {
    let provider = config.agents.get(&run.agent)?;
    if run.memory_reserve_bytes.is_some()
        || (provider.memory_reserve_mb.is_some() && !config.repo_reserve_needs_estimate(&run.agent))
    {
        return None;
    }
    binary_identity(repo, &provider.cmd)
}

pub(super) enum PreparedRequest {
    Attach(OwnershipRecord, Box<Command>, PathBuf),
    Hook(OwnershipRecord, String),
    Acquire(Box<gating::PreparedAcquire>),
    Poll(Option<OwnershipRecord>),
}

pub(super) enum Outcome {
    Launch(Result<()>, Option<OwnershipRecord>, Ownership),
    Stop(Result<Option<EndUsage>>),
    Evict(Result<u64>),
    Restore(Result<RestoreOutcome>),
    Monitor(Monitor),
    Pressure(Vec<(Action, Result<()>)>),
}

pub(super) enum Ownership {
    Verified,
    Exited(Metric<i32>, EndUsage),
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
    eviction: Option<Eviction>,
    restore_request: Option<(String, u64)>,
    pub(super) kind: Work,
    replies: Vec<Responder>,
    waiting_calls: Vec<(u64, String, Value, Responder)>,
}

struct Eviction {
    deadline: Duration,
    applied_control: Arc<AtomicU8>,
}

impl<B: Backend> Workers<B> {
    pub(super) fn new(backend: Arc<B>, workers: usize) -> Result<Self> {
        let (complete, completions) = mpsc::channel();
        Ok(Self {
            lifecycle: Self::pool(Lane::Lifecycle, workers, workers * 4, &backend, &complete)?,
            monitor: Self::pool(
                Lane::Monitor,
                MONITOR_WORKERS,
                MONITOR_CAPACITY,
                &backend,
                &complete,
            )?,
            stop: Self::pool(Lane::Stop, STOP_WORKERS, STOP_CAPACITY, &backend, &complete)?,
            control: Self::pool(
                Lane::Control,
                CONTROL_WORKERS,
                CONTROL_CAPACITY,
                &backend,
                &complete,
            )?,
            completions,
        })
    }

    fn pool(
        lane: Lane,
        count: usize,
        capacity: usize,
        backend: &Arc<B>,
        complete: &mpsc::Sender<(Lane, Completion)>,
    ) -> Result<Pool<B>> {
        let name = match lane {
            Lane::Lifecycle => "lifecycle",
            Lane::Monitor => "monitor",
            Lane::Stop => "stop",
            Lane::Control => "control",
        };
        let (jobs, queue) = mpsc::sync_channel::<Task<B>>(capacity);
        let queue = Arc::new(Mutex::new(queue));
        for index in 0..count {
            let (queue, complete, backend) = (queue.clone(), complete.clone(), backend.clone());
            std::thread::Builder::new()
                .name(format!("vivarium-{name}-{index}"))
                .spawn(move || loop {
                    let task = queue.lock().expect("worker queue poisoned").recv();
                    let Ok(task) = task else { break };
                    if complete.send((lane, task(&backend))).is_err() {
                        break;
                    }
                })?;
        }
        Ok(Pool {
            jobs,
            capacity,
            pending: 0,
        })
    }

    fn pool_mut(&mut self, lane: Lane) -> &mut Pool<B> {
        match lane {
            Lane::Lifecycle => &mut self.lifecycle,
            Lane::Monitor => &mut self.monitor,
            Lane::Stop => &mut self.stop,
            Lane::Control => &mut self.control,
        }
    }

    fn submit(&mut self, task: Task<B>, lane: Lane) -> Result<()> {
        let pool = self.pool_mut(lane);
        // Count queued, running and completed-but-undrained jobs together.
        anyhow::ensure!(pool.pending < pool.capacity, Busy);
        match pool.jobs.try_send(task) {
            Ok(()) => pool.pending += 1,
            Err(TrySendError::Full(_)) => return Err(Busy.into()),
            Err(TrySendError::Disconnected(_)) => bail!("workers unavailable"),
        };
        Ok(())
    }

    pub(super) fn lifecycle_available(&self) -> bool {
        self.lifecycle.pending < self.lifecycle.capacity
    }

    fn pending(&self) -> usize {
        self.lifecycle.pending + self.monitor.pending + self.stop.pending + self.control.pending
    }

    fn timeout(&self, until_tick: Duration) -> Duration {
        if self.pending() != 0 {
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
        self.submit_control(
            client,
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
        )
    }

    pub(super) fn queue_build_cleanup(&mut self, cgroup: BuildCgroup, tracked: bool) -> Result<()> {
        if tracked {
            let now = self.start.elapsed();
            if self.build_cleanups.contains(&cgroup.path)
                || self
                    .build_cleanup_retries
                    .get(&cgroup.path)
                    .is_some_and(|retry| now < retry.retry_at)
            {
                return Ok(());
            }
        }
        let path = cgroup.path.clone();
        // Discarded preparations reuse the control slot freed by their just
        // completed request. Periodic work can retry if the monitor pool fills.
        let lane = if tracked {
            Lane::Monitor
        } else {
            Lane::Control
        };
        let result = self.workers.submit(
            Box::new(move |backend| {
                let removed = backend.remove_build(&cgroup);
                Completion::BuildCleanup(cgroup, tracked, removed)
            }),
            lane,
        );
        if let Err(err) = result {
            if tracked && err.is::<Busy>() {
                self.defer_build_cleanup(
                    path,
                    self.start.elapsed(),
                    "monitor worker queue is full",
                );
                return Ok(());
            }
            return Err(err);
        }
        if tracked {
            self.build_cleanups.insert(path);
        }
        Ok(())
    }

    fn submit_control(&mut self, client: u64, task: Task<B>) -> Result<()> {
        if self.workers.control.pending == CONTROL_CAPACITY {
            // Each connection can wait on one RPC or one build preparation.
            // Disconnect removes these entries before the connection is freed.
            self.deferred_control.insert(client, task);
            Ok(())
        } else {
            self.workers.submit(task, Lane::Control)
        }
    }

    pub(super) fn schedule(&mut self, messages: crate::rpc::Requests) {
        let mut next = Duration::ZERO;
        loop {
            self.scheduler_step(&mut next, self.start.elapsed());
            let timeout = self
                .workers
                .timeout(next.saturating_sub(self.start.elapsed()));
            let message = messages.recv_timeout(timeout);
            let started = Instant::now();
            match message {
                Ok(Message::Request {
                    client,
                    method,
                    params,
                    deadline,
                    peer_pid,
                    reply,
                    fds,
                }) => {
                    // A stop or cleanup already accepted at ingress remains required
                    // even if the peer's reply deadline has passed.
                    if Instant::now() >= deadline && !crate::rpc::required(&method) {
                        let _ = reply.send(Err(RpcError::timeout()));
                    } else {
                        self.dispatch_before(
                            client,
                            &method,
                            params,
                            reply,
                            Some(deadline),
                            peer_pid,
                            fds,
                        );
                    }
                }
                Ok(Message::Events { after, reply }) => {
                    let _ = reply.send(self.store.events(after));
                }
                Ok(Message::Disconnect(client)) => self.disconnect(client),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            self.log_slow_step("request", started.elapsed(), self.start.elapsed());
        }
    }

    pub(super) fn scheduler_step(&mut self, next: &mut Duration, now: Duration) {
        let started = Instant::now();
        self.drain_work(now);
        if now >= *next {
            *next = now + SAMPLE_INTERVAL;
            if self.tick_at(now).is_err() {
                eprintln!("vivarium: scheduler update failed");
            }
            self.clean_retired_shims();
        }
        self.log_slow_step("update", started.elapsed(), self.start.elapsed());
    }

    fn log_slow_step(&mut self, kind: &str, elapsed: Duration, now: Duration) {
        if elapsed > SLOW_STEP
            && self.last_slow_step.map_or(true, |last| {
                now.saturating_sub(last) >= SLOW_STEP_LOG_INTERVAL
            })
        {
            self.last_slow_step = Some(now);
            eprintln!("vivarium: scheduler {kind} took {} ms", elapsed.as_millis());
        }
    }

    pub(super) fn dispatch(&mut self, client: u64, method: &str, params: Value, reply: Responder) {
        self.dispatch_before(client, method, params, reply, None, None, Vec::new());
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_before(
        &mut self,
        client: u64,
        method: &str,
        params: Value,
        reply: Responder,
        deadline: Option<Instant>,
        peer_pid: Option<u32>,
        fds: Vec<std::os::fd::OwnedFd>,
    ) {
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
                validate_request_id(run.request_id.as_deref())?;
                if let Some(agent) = self.agent_for_run(&run) {
                    let _ = reply.send(Ok(Reply::Value(json!(self.view(agent)))));
                    return Ok(());
                }
                let config_path = self.paths.config.clone();
                let reply = reply.clone();
                self.workers
                    .submit(
                        Box::new(move |_| {
                            let result = (|| {
                                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                                    return Err(RpcError::timeout().into());
                                }
                                let repo = repository(&run.repo)?;
                                let config =
                                    load_config(&config_path, Some(&repo)).map_err(|err| {
                                        if err.is::<vivarium_core::config::ConfigError>() {
                                            err
                                        } else {
                                            err.context("cannot read the repository config")
                                        }
                                    })?;
                                let binary = run_binary(&run, &repo, &config);
                                Ok(Box::new(PreparedRun {
                                    repo,
                                    config,
                                    binary,
                                }))
                            })();
                            Completion::Run(run, reply, deadline, result)
                        }),
                        Lane::Lifecycle,
                    )
                    .map_err(public_error)
            }),
            "resume" => parse(params).and_then(|Resume { id, request_id }| {
                validate_request_id(request_id.as_deref())?;
                self.resume(&id, request_id)
                    .map(|view| self.launch_reply(view, reply.clone()))
                    .map_err(public_error)
            }),
            "stop" => parse(params).and_then(|ById { id }| {
                self.request_stop(&id, reply.clone()).map_err(public_error)
            }),
            "restore" => parse(params).and_then(|Restore { id, cp, request_id }| {
                validate_request_id(request_id.as_deref())?;
                self.start_restore(&id, cp, request_id, Some(reply.clone()), deadline)
                    .map_err(public_error)
            }),
            "attach" => parse(params).and_then(|Attach { id, tty, term }| {
                let record = self.attach_target(&id, &tty, &term).map_err(public_error)?;
                self.prepare_request(client, reply.clone(), move |backend| {
                    verify(backend, &record)?;
                    let command = backend.attach(&record, &term);
                    Ok(PreparedRequest::Attach(record, Box::new(command), tty))
                })
                .map_err(public_error)
            }),
            "event" => parse(params).and_then(|Hook { id, kind }| {
                let record = self
                    .get(&id)
                    .and_then(|agent| agent.ownership.context("agent is not running"))
                    .map_err(public_error)?;
                self.prepare_request(client, reply.clone(), move |backend| {
                    verify(backend, &record)?;
                    Ok(PreparedRequest::Hook(record, kind))
                })
                .map_err(public_error)
            }),
            "gate.acquire" => parse(params).and_then(|request: gating::Acquire| {
                let paths = self.paths.clone();
                let targets = if let Some(id) = &request.agent {
                    vec![self.get(id).map_err(public_error)?]
                } else {
                    self.agents
                        .values()
                        .filter(|agent| {
                            agent.state.treatment().has_live_scope
                                && agent.ownership.is_some()
                                && agent.stop_intent.is_none()
                        })
                        .cloned()
                        .collect()
                };
                self.prepare_request(client, reply.clone(), move |backend| {
                    Ok(PreparedRequest::Acquire(Box::new(request.prepare(
                        backend,
                        &paths.config,
                        targets,
                    )?)))
                })
                .map_err(public_error)
            }),
            "gate.poll" => {
                if let Some(record) = self.gate_poll_target(client) {
                    self.prepare_request(client, reply.clone(), move |backend| {
                        let verified = verify(backend, &record).ok().map(|()| record);
                        Ok(PreparedRequest::Poll(verified))
                    })
                    .map_err(public_error)
                } else {
                    let _ = reply.send(self.finish_request(client, PreparedRequest::Poll(None)));
                    Ok(())
                }
            }
            "exec.prepare" => parse(params).and_then(|request: ExecPrepare| {
                // B5: probe/config/sample/evidence I/O runs on the
                // Lifecycle lane; claim+record stay on the scheduler.
                let backend = self.backend.clone();
                let config_path = self.paths.config.clone();
                let state_path = self.paths.state.clone();
                let reply = reply.clone();
                self.workers
                    .submit(
                        Box::new(move |_| {
                            let result = (|| {
                                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                                    return Err(RpcError::timeout());
                                }
                                prepare_exec(&*backend, &config_path, &state_path, &request)
                            })();
                            Completion::ExecPrepare {
                                peer_pid,
                                request: Box::new(request),
                                reply,
                                deadline,
                                prepared: result.map(Box::new),
                            }
                        }),
                        Lane::Lifecycle,
                    )
                    .map_err(public_error)
            }),
            _ => {
                let _ = reply.send(self.handle_with_fds(client, method, params, fds, peer_pid));
                return;
            }
        };
        if let Err(err) = result {
            let _ = reply.send(Err(err));
        }
    }

    fn prepare_request(
        &mut self,
        client: u64,
        reply: Responder,
        prepare: impl FnOnce(&B) -> Result<PreparedRequest> + Send + 'static,
    ) -> Result<()> {
        self.submit_control(
            client,
            Box::new(move |backend| Completion::Request(client, reply, prepare(backend))),
        )
    }

    fn finish_request(&mut self, client: u64, request: PreparedRequest) -> Response {
        let result = match request {
            PreparedRequest::Attach(record, command, tty) => self
                .check_current_ownership(&record)
                .map(|_| Reply::Attach(command, tty)),
            PreparedRequest::Hook(record, kind) => self
                .hook(&record, &kind)
                .map(|()| Reply::Value(json!({"ok": true}))),
            PreparedRequest::Acquire(request) => self.acquire(client, *request).map(Reply::Value),
            PreparedRequest::Poll(verified) => self.poll_gate(client, verified).map(Reply::Value),
        };
        result.map_err(public_error)
    }

    pub(super) fn save_legacy_history(
        &mut self,
        agent: &Agent,
        sample: crate::store::Sample,
    ) -> Result<()> {
        let Some(ownership) = agent.ownership.as_ref() else {
            return Ok(());
        };
        let sample_id = format!(
            "{}:{}:{}",
            agent.id.0, ownership.root_pid, ownership.root_start_ticks
        );
        if !self.queue_history(
            sample_id,
            HistorySample::Legacy {
                repo: agent.repo.clone(),
                provider: agent.provider.clone(),
                sample,
            },
        ) {
            self.history_failures = self.history_failures.saturating_add(1);
            bail!(
                "history queue full; failed to retain sample for {}",
                agent.id
            );
        }
        self.submit_pending_history(self.start.elapsed());
        Ok(())
    }

    pub(super) fn retry_finished_history(&mut self, launch: i64) {
        if self.queue_history(
            FinishedSample::sample_id(launch),
            HistorySample::Finished(launch),
        ) {
            self.submit_pending_history(self.start.elapsed());
        }
    }

    fn queue_history(&mut self, sample_id: String, sample: HistorySample) -> bool {
        if self.pending_history_ids.contains(&sample_id) {
            return true;
        }
        if self.pending_history_ids.len() >= HISTORY_PENDING_CAPACITY {
            return false;
        }
        self.pending_history_ids.insert(sample_id.clone());
        self.pending_history.push_back(HistoryRecord {
            sample_id,
            sample,
            attempts: 0,
            retry_at: Duration::ZERO,
            failed: false,
        });
        true
    }

    pub(super) fn reload_pending_history(&mut self, now: Duration) {
        if self.pending_history_ids.len() < HISTORY_PENDING_CAPACITY {
            match self.store.pending_history(HISTORY_PENDING_CAPACITY) {
                Ok(launches) => {
                    for launch in launches {
                        if !self.queue_history(
                            FinishedSample::sample_id(launch),
                            HistorySample::Finished(launch),
                        ) {
                            break;
                        }
                    }
                }
                Err(err) => eprintln!("vivarium: cannot reload pending agent history: {err}"),
            }
        }
        self.submit_pending_history(now);
    }

    pub(super) fn submit_pending_history(&mut self, now: Duration) {
        let queued = self.pending_history.len();
        for _ in 0..queued {
            let Some(record) = self.pending_history.pop_front() else {
                break;
            };
            if now < record.retry_at {
                self.pending_history.push_back(record);
                continue;
            }
            let paths = self.paths.clone();
            let task_record = record.clone();
            let task = Box::new(move |_: &B| {
                let result = (|| -> Result<()> {
                    let database = paths.state.join("vivarium.sqlite3");
                    match &task_record.sample {
                        HistorySample::Legacy {
                            repo,
                            provider,
                            sample,
                        } => {
                            let config = load_config(&paths.config, Some(repo))?;
                            if let Some(provider) = config.agents.get(provider) {
                                let signature = CommandSignature::new(
                                    repo.clone(),
                                    std::slice::from_ref(&provider.cmd),
                                );
                                Store::connect(&database)?.sample_once(
                                    &signature_string(&signature)?,
                                    sample,
                                    &task_record.sample_id,
                                )?;
                            }
                        }
                        HistorySample::Finished(launch) => {
                            Store::connect(&database)?.retry_finished_sample(*launch)?;
                        }
                    }
                    Ok(())
                })();
                Completion::HistorySaved(task_record, result)
            });
            if let Err(err) = self.workers.submit(task, Lane::Monitor) {
                self.defer_history(record, now, &err.to_string());
                break;
            }
        }
    }

    fn defer_history(&mut self, mut record: HistoryRecord, now: Duration, error: &str) {
        let was_failed = record.failed;
        record.attempts = record.attempts.saturating_add(1).min(HISTORY_RETRY_LIMIT);
        record.failed = record.attempts == HISTORY_RETRY_LIMIT;
        if record.failed && !was_failed {
            self.history_failures = self.history_failures.saturating_add(1);
        }
        let delay = if record.failed {
            HISTORY_FAILED_RETRY_DELAY
        } else {
            Duration::from_secs(1_u64 << (record.attempts - 1)).min(HISTORY_RETRY_MAX_DELAY)
        };
        record.retry_at = now.saturating_add(delay);
        if record.failed {
            eprintln!(
                "vivarium: agent history for {} exhausted {} retries; retaining it and retrying in {}s: {error}",
                record.sample_id,
                HISTORY_RETRY_LIMIT,
                delay.as_secs()
            );
        } else {
            eprintln!(
                "vivarium: cannot save agent history for {} (attempt {}): {error}",
                record.sample_id, record.attempts
            );
        }
        self.pending_history.push_back(record);
    }

    pub(super) fn retire_agent_shims(&mut self, id: &AgentId) -> Result<()> {
        if retire_shims(&self.paths.runtime, id)? {
            self.shims_dirty = true;
            self.clean_retired_shims();
        }
        Ok(())
    }

    fn clean_retired_shims(&mut self) {
        if self.shims_cleanup_active || !self.shims_dirty {
            return;
        }
        let path = self.paths.runtime.join(RETIRED_SHIMS);
        let clean = Box::new(move |_: &B| {
            match std::fs::read_dir(path) {
                Ok(entries) => {
                    for entry in entries {
                        if entry
                            .and_then(|entry| std::fs::remove_dir_all(entry.path()))
                            .is_err()
                        {
                            eprintln!("vivarium: cannot delete retired PATH shims");
                        }
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => eprintln!("vivarium: cannot read retired PATH shims"),
            }
            Completion::ShimCleanup
        });
        if self.workers.submit(clean, Lane::Monitor).is_ok() {
            self.shims_dirty = false;
            self.shims_cleanup_active = true;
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

    pub(super) fn drain_work(&mut self, now: Duration) {
        while let Ok((lane, completion)) = self.workers.completions.try_recv() {
            self.receive_work(lane, completion);
        }
        self.expire_evictions(now);
    }

    #[cfg(test)]
    pub(super) fn await_work(&mut self) {
        while self.workers.pending() != 0 {
            self.await_completion();
        }
    }

    #[cfg(test)]
    pub(super) fn await_completion(&mut self) {
        let (lane, completion) = self
            .workers
            .completions
            .recv_timeout(Duration::from_secs(1))
            .expect("worker completion");
        self.receive_work(lane, completion);
    }

    fn receive_work(&mut self, lane: Lane, completion: Completion) {
        self.workers.pool_mut(lane).pending -= 1;
        let retry_history = !matches!(&completion, Completion::HistorySaved(_, Err(_)));
        match completion {
            Completion::Request(client, reply, result) => {
                let acquire = matches!(result.as_ref(), Ok(PreparedRequest::Acquire(_)));
                let response = result
                    .map_err(public_error)
                    .and_then(|request| self.finish_request(client, request));
                let acquired = acquire && response.is_ok();
                if reply.send(response).is_err() && acquired {
                    self.disconnect(client);
                }
            }
            Completion::BuildCleanup(cgroup, tracked, removed) => {
                if tracked {
                    self.build_cleanups.remove(&cgroup.path);
                }
                match removed {
                    Ok(true) if tracked => {
                        if let Err(err) = self.finish_build_cleanup(&cgroup) {
                            self.defer_build_cleanup(
                                cgroup.path,
                                self.start.elapsed(),
                                &err.to_string(),
                            );
                        }
                    }
                    Ok(false) if tracked => self.defer_build_cleanup(
                        cgroup.path,
                        self.start.elapsed(),
                        "build cgroup is still populated",
                    ),
                    Err(err) if tracked => self.defer_build_cleanup(
                        cgroup.path,
                        self.start.elapsed(),
                        &err.to_string(),
                    ),
                    Err(err) => eprintln!("vivarium: cannot clean up a build cgroup: {err}"),
                    Ok(_) => {}
                }
            }
            #[cfg(test)]
            Completion::History => {}
            Completion::HistorySaved(record, result) => match result {
                Ok(()) => {
                    self.pending_history_ids.remove(&record.sample_id);
                }
                Err(err) => {
                    self.defer_history(record, self.start.elapsed(), &err.to_string());
                }
            },
            Completion::ShimCleanup => self.shims_cleanup_active = false,
            Completion::ExecPrepare {
                peer_pid,
                request,
                reply,
                deadline,
                prepared,
            } => {
                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    let _ = reply.send(Err(RpcError::timeout()));
                    return;
                }
                match prepared {
                    Ok(prepared) => {
                        let _ = reply.send(
                            self.exec_prepare_finish(peer_pid, *request, *prepared)
                                .map(Reply::Value),
                        );
                    }
                    Err(err) => {
                        let _ = reply.send(Err(err));
                    }
                }
            }
            Completion::Run(run, reply, deadline, result) => {
                if let Some(agent) = self.agent_for_run(&run) {
                    let _ = reply.send(Ok(Reply::Value(json!(self.view(agent)))));
                    return;
                }
                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    let _ = reply.send(Err(RpcError::timeout()));
                    return;
                }
                match result.and_then(|prepared| {
                    let PreparedRun {
                        repo,
                        config,
                        binary,
                    } = *prepared;
                    self.run_prepared(run, repo, config, binary.as_ref())
                }) {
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
            Completion::Agent(id, generation, finished_at, result) => {
                let mut result = *result;
                if self.detached_evictions.get(&id) == Some(&generation) {
                    self.detached_evictions.remove(&id);
                    return;
                }
                if self.flights.get(&id).is_some_and(|flight| {
                    (flight.generation == generation || flight.superseded == Some(generation))
                        && flight
                            .eviction
                            .as_ref()
                            .is_some_and(|eviction| finished_at >= eviction.deadline)
                }) {
                    result = Outcome::Evict(Err(anyhow!("eviction snapshot deadline expired")));
                }
                if let Err(err) = self.complete_work(&id, generation, result) {
                    eprintln!("vivarium: {err}");
                }
            }
        }
        if matches!(lane, Lane::Control) && self.workers.control.pending < CONTROL_CAPACITY {
            if let Some((_, task)) = self.deferred_control.pop_first() {
                if let Err(err) = self.workers.submit(task, Lane::Control) {
                    eprintln!("vivarium: {err}");
                }
            }
        }
        if matches!(lane, Lane::Monitor) && retry_history {
            self.submit_pending_history(self.start.elapsed());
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
        let (token, target, start) = (cancel.clone(), id.clone(), self.start);
        self.workers.submit(
            Box::new(move |backend| {
                let result = task(backend, &token);
                Completion::Agent(target, generation, start.elapsed(), Box::new(result))
            }),
            match kind {
                Work::Monitor | Work::Pressure => Lane::Monitor,
                Work::Stop => Lane::Stop,
                _ => Lane::Lifecycle,
            },
        )?;
        Ok(self.flights.entry(id).or_insert(Flight {
            generation,
            superseded: None,
            cancel,
            eviction: None,
            restore_request: None,
            kind,
            replies: Vec::new(),
            waiting_calls: Vec::new(),
        }))
    }

    pub(super) fn start_launch(&mut self, agent: Agent) -> Result<()> {
        anyhow::ensure!(self.workers.lifecycle_available(), Busy);
        let id = agent.id.clone();
        let paths = self.paths.clone();
        let background = agent.priority == Priority::Background;
        let limits = Limits {
            memory_max: Some(agent.memory_max),
            // D28: a capped agent must hit its own memcg limit instead of
            // spilling past it into host swap.
            memory_swap_max: (self.caps.delegated_memory && self.caps.swap).then_some(0),
            cpu_weight: agent.cpu_weight_under(background.then_some(self.cpu_weight).flatten()),
            cpu_max: agent.cpu_max_under(background.then_some(self.cpu_max).flatten()),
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
                    Ownership::Exited(
                        backend.exit_code(record),
                        EndUsage::read(backend.platform(), record),
                    )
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
        let kind = self.flights.get(id).map(|flight| flight.kind);
        if agent.ownership.is_some() || kind == Some(Work::Launch) {
            let previous = agent.stop_intent.as_ref();
            let intent = StopIntent {
                state: AgentState::Done,
                reason: "user_stop".into(),
                checkpoint: previous.and_then(|intent| intent.checkpoint),
                started: previous.is_some_and(|intent| intent.started),
            };
            if previous != Some(&intent) {
                agent.stop_intent = Some(intent);
                if kind == Some(Work::Launch) {
                    self.store
                        .cancel_launch(id, agent.stop_intent.as_ref().unwrap())?;
                    self.agents.insert(id.clone(), agent.clone());
                } else {
                    self.put(agent.clone(), None)?;
                }
            }
        }
        if let Some(flight) = self.flights.get(id) {
            match flight.kind {
                Work::Launch | Work::Evict | Work::Monitor | Work::Pressure
                    if flight.superseded.is_none() =>
                {
                    let generation = self.next_generation(id);
                    let preempt_at = self.start.elapsed() + STOP_PREEMPT;
                    let flight = self.flights.get_mut(id).expect("pending work");
                    flight.cancel.store(true, Ordering::Release);
                    flight.superseded = Some(flight.generation);
                    flight.generation = generation;
                    if let Some(eviction) = &mut flight.eviction {
                        eviction.deadline = eviction.deadline.min(preempt_at);
                    }
                }
                Work::Restore => {
                    self.flights
                        .get_mut(id)
                        .expect("restore flight")
                        .waiting_calls
                        .push((0, "stop".into(), json!({"id":id}), reply));
                    return Ok(());
                }
                _ => {}
            }
            self.flights
                .get_mut(id)
                .expect("pending work")
                .replies
                .push(reply);
        } else if agent.ownership.is_some() {
            self.queue_stop(agent, &mut vec![reply])?;
        } else {
            if agent.state != AgentState::Done {
                self.next_generation(id);
                self.change(agent, AgentState::Done, "user_stop", None)?;
                self.admission.cancel(id);
                self.admission.finish(id);
            } else {
                self.retire_agent_shims(id)?;
            }
            let _ = reply.send(self.agent_response(id));
        }
        Ok(())
    }

    pub(super) fn queue_stop(&mut self, agent: Agent, replies: &mut Vec<Responder>) -> Result<()> {
        let id = agent.id.clone();
        match self.start_stop(agent) {
            Ok(flight) => {
                flight.replies.append(replies);
                if let Some(mut deferred) = self.deferred_stops.remove(&id) {
                    self.flights
                        .get_mut(&id)
                        .expect("stop flight")
                        .replies
                        .append(&mut deferred);
                }
            }
            Err(err) if err.is::<Busy>() => {
                if !replies.is_empty() {
                    self.deferred_stops.entry(id).or_default().append(replies);
                }
            }
            Err(err) => return Err(err),
        }
        Ok(())
    }

    pub(super) fn retry_stop(&mut self, agent: Agent, now: Duration) -> Result<()> {
        if self
            .stop_retry
            .get(&agent.id)
            .is_some_and(|(next, _)| now < *next)
        {
            return Ok(());
        }
        self.queue_stop(agent, &mut Vec::new())
    }

    fn start_stop(&mut self, agent: Agent) -> Result<&mut Flight> {
        let emergency = agent
            .stop_intent
            .as_ref()
            .is_some_and(StopIntent::uncheckpointed_eviction);
        let paths = self.paths.clone();
        let record = agent.ownership.context("no ownership record")?;
        self.submit(agent.id, Work::Stop, move |backend, token| {
            Outcome::Stop((|| {
                check_cancelled(token)?;
                let platform = backend.platform();
                let before = EndUsage::read(platform, &record);
                let verification = verify(backend, &record);
                if verification.is_err() && backend.exited(&record).unwrap_or(false) {
                    return Ok(Some(EndUsage::read(platform, &record).or_earlier(before)));
                }
                verification?;

                let mut log_manifest = false;
                let left = if emergency {
                    let mut authorize = || {
                        let mut check = || -> Result<bool> {
                            let store = Store::connect(&paths.state.join("vivarium.sqlite3"))?;
                            let current = store.agent(&record.agent)?;
                            anyhow::ensure!(
                                current.ownership.as_ref() == Some(&record),
                                "agent ownership changed"
                            );
                            let intent = current.stop_intent.context("no stop record")?;
                            if !intent.uncheckpointed_eviction() {
                                return Ok(true);
                            }
                            let config = load_config(&paths.config, None)?;
                            if !config.allow_eviction_without_checkpoint {
                                return Ok(false);
                            }
                            // This marker records the attempt. Recovery always
                            // needs its own fresh authorization before signalling.
                            if !intent.started {
                                store.begin_emergency_stop(&record)?;
                            }
                            let critical = platform.host_memory().is_ok_and(|host| {
                                memory_level(
                                    host,
                                    platform
                                        .host_psi(PsiResource::Memory)
                                        .unwrap_or(Metric::Unavailable),
                                    config.admission.headroom,
                                    config.pressure.memory,
                                ) == Level::Critical
                            });
                            log_manifest = critical;
                            Ok(critical)
                        };
                        check().map_err(|err| PlatformError::Other(format!("{err:#}")))
                    };
                    match platform
                        .terminate_if(&record, TERM_GRACE, Some(&mut authorize))
                        .context("cannot stop the agent")?
                    {
                        Some(left) => left,
                        None if backend.exited(&record).unwrap_or(false) => 0,
                        None => return Ok(None),
                    }
                } else {
                    platform
                        .terminate(&record, TERM_GRACE)
                        .context("cannot stop the agent")?
                };
                anyhow::ensure!(left == 0, "processes remain after stop");
                if log_manifest {
                    log_eviction_manifest(&record);
                }
                Ok(Some(EndUsage::read(platform, &record).or_earlier(before)))
            })())
        })
    }

    pub(super) fn start_eviction(&mut self, id: &AgentId) -> Result<()> {
        let agent = self.get(id)?;
        anyhow::ensure!(agent.stop_intent.is_none(), "agent is already stopping");
        anyhow::ensure!(!self.detached_evictions.contains_key(id), Busy);
        let paths = self.paths.clone();
        let record = agent.ownership.context("no ownership record")?;
        let deadline = self.start.elapsed() + EVICT_SNAPSHOT_DEADLINE;
        let applied_control = Arc::new(AtomicU8::new(0));
        let status = applied_control.clone();
        let flight = self.submit(id.clone(), Work::Evict, move |backend, token| {
            Outcome::Evict((|| {
                check_cancelled(token)?;
                verify(backend, &record)?;
                check_cancelled(token)?;
                let platform = backend.platform();
                let caps = platform.capabilities();
                let frozen = caps.cgroup_freeze && platform.freeze_children(&record, true).is_ok();
                if frozen {
                    status.store(CHECKPOINT_FROZEN, Ordering::Release);
                } else if !agent.throttle.memory_high && caps.delegated_memory {
                    if let Ok(usage) = platform.usage(&record.agent) {
                        check_cancelled(token)?;
                        // Cap further growth while keeping the owned scope alive.
                        let limits = Limits {
                            memory_high: Some(usage.memory_current.min(agent.memory_max)),
                            ..Limits::default()
                        };
                        if platform.set_limits(&record, &limits).is_ok() {
                            status.store(CHECKPOINT_MEMORY_HIGH, Ordering::Release);
                        }
                    }
                }
                check_cancelled(token)?;
                let config = load_config(&paths.config, Some(&agent.repo))?;
                check_cancelled(token)?;
                let store = Store::connect(&paths.state.join("vivarium.sqlite3"))?;
                backend.snapshot(
                    &record,
                    &config.worktree.copy_untracked,
                    &store.checkpoint_registration(&record.agent),
                )
            })())
        })?;
        flight.eviction = Some(Eviction {
            deadline,
            applied_control,
        });
        self.checkpoint_holds.insert(id.clone());
        Ok(())
    }

    fn expire_evictions(&mut self, now: Duration) {
        let expired: Vec<_> = self
            .flights
            .iter()
            .filter(|(_, flight)| {
                flight
                    .eviction
                    .as_ref()
                    .is_some_and(|eviction| now >= eviction.deadline)
            })
            .map(|(id, flight)| (id.clone(), flight.generation, flight.superseded))
            .collect();
        for (id, generation, superseded) in expired {
            self.flights[&id].cancel.store(true, Ordering::Release);
            // The snapshot can still have a worker. Its generation is retired
            // when completing this flight, and stop uses its own worker pool.
            self.detached_evictions
                .insert(id.clone(), superseded.unwrap_or(generation));
            let outcome = Outcome::Evict(Err(anyhow!("eviction snapshot deadline expired")));
            if let Err(err) = self.complete_work(&id, generation, outcome) {
                eprintln!("vivarium: {err}");
            }
        }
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
        anyhow::ensure!(agent.ownership.is_some(), "no ownership record");
        let memory_blocked = self.memory_blocked.clone();
        self.submit(id.clone(), Work::Pressure, move |backend, token| {
            Outcome::Pressure(
                PressureWork {
                    backend,
                    record: agent
                        .ownership
                        .as_ref()
                        .expect("validated ownership record"),
                    agent: &agent,
                    memory_blocked: &memory_blocked,
                    token,
                }
                .apply(actions),
            )
        })?;
        Ok(())
    }

    fn start_restore(
        &mut self,
        id: &AgentId,
        cp: u64,
        request_id: Option<String>,
        reply: Option<Responder>,
        deadline: Option<Instant>,
    ) -> Result<()> {
        let agent = self.get(id)?;
        if let Some(request_id) = &request_id {
            let result = self
                .store
                .restore_result(id, request_id)
                .context(RESTORE_ERROR)?
                .or_else(|| {
                    agent
                        .restore_requests
                        .get(request_id)
                        .map(|&(requested, saved)| {
                            (
                                requested,
                                RestoreOutcome {
                                    saved,
                                    preserved: Vec::new(),
                                },
                            )
                        })
                });
            if let Some((requested, result)) = result {
                anyhow::ensure!(
                    cp == requested,
                    "request ID already used for a different checkpoint"
                );
                if let Some(reply) = reply {
                    let _ = reply.send(Ok(restore_response(&result)));
                }
                return Ok(());
            }
            if let Some(flight) = self.flights.get_mut(id) {
                if let Some((pending, requested)) = &flight.restore_request {
                    if pending == request_id {
                        anyhow::ensure!(
                            cp == *requested,
                            "request ID already used for a different checkpoint"
                        );
                        flight.replies.extend(reply);
                        return Ok(());
                    }
                }
            }
        }
        anyhow::ensure!(
            agent.ownership.is_none() && agent.state != AgentState::Starting,
            "stop the agent before restoring"
        );
        let worktree = agent.worktree.context("no worktree")?;
        let pending = self.store.pending_restore(id).context(RESTORE_ERROR)?;
        if let Some(pending) = &pending {
            anyhow::ensure!(
                pending.target == cp && pending.request_id == request_id,
                "another checkpoint restore is pending"
            );
        } else {
            anyhow::ensure!(
                self.store.has_snapshot(id, cp).context(RESTORE_ERROR)?,
                "checkpoint not found"
            );
        }
        let paths = self.paths.clone();
        let target = id.clone();
        let operation = request_id.clone();
        let flight = self.submit(id.clone(), Work::Restore, move |backend, token| {
            Outcome::Restore((|| {
                check_cancelled(token)?;
                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    return Err(RpcError::timeout().into());
                }
                backend
                    .verify_worktree(
                        &agent.repo,
                        &target,
                        &worktree,
                        agent.worktree_setup_required,
                    )
                    .context(RESTORE_ERROR)?;
                let store =
                    Store::connect(&paths.state.join("vivarium.sqlite3")).context(RESTORE_ERROR)?;
                if let Some(pending) = pending {
                    return backend
                        .recover_restore(&worktree, &target, cp, &pending.plan, |result| {
                            store.record_restore_checkout(&target, result)
                        })
                        .context(RESTORE_ERROR);
                }
                let config =
                    load_config(&paths.config, Some(&agent.repo)).context(RESTORE_ERROR)?;
                backend
                    .restore(
                        &worktree,
                        &target,
                        cp,
                        &config.worktree.copy_untracked,
                        &store.restore_registration(&target, operation.as_deref(), cp),
                        |update| store.journal_restore(&target, operation.as_deref(), cp, update),
                    )
                    .context(RESTORE_ERROR)
            })())
        })?;
        flight.restore_request = request_id.map(|request_id| (request_id, cp));
        flight.replies.extend(reply);
        Ok(())
    }

    pub(super) fn defer_restore(&mut self, id: &AgentId) {
        self.restore_retries
            .insert(id.clone(), self.start.elapsed() + RESTORE_RETRY_DELAY);
    }

    pub(super) fn retry_pending_restore(&mut self, now: Duration) {
        if !self.workers.lifecycle_available() {
            return;
        }
        let Some(id) = self
            .restore_retries
            .iter()
            .filter(|(id, due)| now >= **due && !self.flights.contains_key(*id))
            .min_by_key(|(_, due)| *due)
            .map(|(id, _)| id.clone())
        else {
            return;
        };
        let result = self.store.pending_restore(&id).and_then(|pending| {
            if let Some(pending) = pending {
                self.start_restore(&id, pending.target, pending.request_id, None, None)?;
            }
            Ok(())
        });
        if let Err(err) = result {
            eprintln!("vivarium: cannot retry restore for {id}: {err:#}");
            self.restore_retries.insert(id, now + RESTORE_RETRY_DELAY);
        } else {
            self.restore_retries.remove(&id);
        }
    }

    fn agent_response(&self, id: &AgentId) -> Response {
        self.get(id)
            .map(|agent| Reply::Value(json!(self.view(&agent))))
            .map_err(public_error)
    }

    fn reconcile_agent(&mut self, id: &AgentId) -> Result<()> {
        if self.flights.contains_key(id) {
            return Ok(());
        }
        let agent = self.store.agent(id)?;
        self.agents.insert(id.clone(), agent.clone());
        if agent.state != AgentState::Starting {
            return Ok(());
        }
        if agent.ownership.is_some() {
            if !self.admission.update_usage(id, Metric::Unavailable) {
                self.admission.cancel(id);
                self.admission
                    .recover(job(&agent, self.caps.delegated_memory), Metric::Unavailable)?;
            }
            if agent.stop_intent.is_some() {
                self.retry_stop(agent, self.start.elapsed())
            } else {
                self.start_monitor(agent).or_else(skip_busy)
            }
        } else {
            if agent.stop_intent.is_some() {
                self.complete_stop(agent)?;
            } else {
                self.change(agent, AgentState::Error, "launch_interrupted", None)?;
                self.admission.finish(id);
            }
            self.admission.cancel(id);
            Ok(())
        }
    }

    pub(super) fn reconcile_orphaned_starts(&mut self) {
        self.orphaned_starts.retain(|id, _| {
            self.agents
                .get(id)
                .is_some_and(|a| a.state == AgentState::Starting)
                && !self.flights.contains_key(id)
        });
        let mut retry = Vec::new();
        for agent in self.agents.values() {
            if agent.state == AgentState::Starting && !self.flights.contains_key(&agent.id) {
                let ticks = self.orphaned_starts.entry(agent.id.clone()).or_default();
                *ticks = ticks.saturating_add(1);
                if *ticks > 2 {
                    retry.push(agent.id.clone());
                }
            }
        }
        for id in retry {
            if let Err(err) = self.reconcile_agent(&id) {
                eprintln!("vivarium: cannot reconcile agent {id}: {err}");
            }
        }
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
        if kind == Work::Restore {
            if result.is_err() && !matches!(self.store.pending_restore(id), Ok(None)) {
                self.admission.cancel(id);
                self.defer_restore(id);
            } else {
                self.restore_retries.remove(id);
            }
        }
        if let Err(err) = &result {
            if kind == Work::Restore && flight.replies.is_empty() {
                eprintln!("vivarium: cannot finish restore for {id}: {err:#}");
            }
            if kind == Work::Evict && flight.superseded.is_none() && !err.is::<Busy>() {
                self.pressure_outcome(Action::Evict(id.clone()), Err(anyhow!("{err}")));
            }
            if let Err(err) = self.reconcile_agent(id) {
                eprintln!("vivarium: cannot reconcile agent {id}: {err}");
            }
        }
        for reply in flight.replies {
            let response = match &result {
                Ok(Some(result)) => Ok(restore_response(result)),
                Ok(None) => self.agent_response(id),
                Err(err) => Err(work_error(err)),
            };
            let _ = reply.send(response);
        }
        for (client, method, params, reply) in flight.waiting_calls {
            if kind == Work::Restore {
                self.dispatch(client, &method, params, reply);
            } else if flight.superseded.is_some() {
                let _ = reply.send(Err(RpcError::domain("agent launch was cancelled")));
            } else if let Err(err) = &result {
                let _ = reply.send(Err(work_error(err)));
            } else {
                self.dispatch(client, &method, params, reply);
            }
        }
        result.map(|_| ())
    }

    fn apply_completion(
        &mut self,
        id: &AgentId,
        flight: &mut Flight,
        outcome: Outcome,
    ) -> Result<Option<RestoreOutcome>> {
        let current = self.get(id)?;
        let durable = self.store.agent(id)?;
        anyhow::ensure!(
            current.state == durable.state
                && (flight.kind == Work::Stop || current.stop_intent == durable.stop_intent)
                && (flight.kind == Work::Launch || current.ownership == durable.ownership),
            "agent changed during background work"
        );
        let mut agent = if matches!(flight.kind, Work::Launch | Work::Stop) {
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
                if let Ownership::Exited(exit_code, end) = ownership {
                    if result.is_ok() {
                        self.observe_unverified(agent, true, exit_code, end)?;
                        return Ok(None);
                    }
                    agent.ownership = None;
                }
                if agent.stop_intent.is_some() {
                    if agent.ownership.is_some() {
                        // Even a cancelled launch may have opened the pane gate.
                        self.queue_stop(agent, &mut flight.replies)?;
                    } else {
                        self.complete_stop(agent)?;
                    }
                } else if result.is_ok() && matches!(ownership, Ownership::Verified) {
                    self.change(agent.clone(), AgentState::Running, "admitted", None)?;
                    agent.state = AgentState::Running;
                    self.start_monitor(agent).or_else(skip_busy)?;
                } else {
                    let no_workload = agent.ownership.is_none();
                    let reason = if matches!(&result, Err(err) if err.is::<ProviderChanged>()) {
                        "provider_changed"
                    } else if result.is_err() || no_workload {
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
                // Start markers and user upgrades can both be written while
                // termination is in flight. Reconcile against the durable intent.
                self.agents.insert(id.clone(), agent.clone());
                if matches!(result, Ok(None)) {
                    if agent
                        .stop_intent
                        .as_ref()
                        .is_some_and(StopIntent::uncheckpointed_eviction)
                    {
                        agent.stop_intent = None;
                        let state = if agent.throttle.reason().is_some() {
                            AgentState::Throttled
                        } else {
                            AgentState::Running
                        };
                        self.change(agent, state, "emergency_eviction_cancelled", None)?;
                        self.stop_retry.remove(id);
                        self.checkpoint_holds.remove(id);
                        self.pressure.record_outcome(
                            Action::Evict(id.clone()),
                            false,
                            self.start.elapsed(),
                        );
                    } else {
                        self.queue_stop(agent, &mut flight.replies)?;
                    }
                    return Ok(None);
                }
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
                self.complete_stop_with_usage(agent, result?.expect("stop result"))?;
            }
            Outcome::Evict(result) => {
                let checkpoint = result.ok();
                if agent.stop_intent.is_none() {
                    if checkpoint.is_none() {
                        let control = flight
                            .eviction
                            .as_ref()
                            .expect("eviction flight")
                            .applied_control
                            .load(Ordering::Acquire);
                        agent.throttle.cpu_freeze |= control == CHECKPOINT_FROZEN;
                        agent.throttle.memory_high |= control == CHECKPOINT_MEMORY_HIGH;
                    }
                    if checkpoint.is_none()
                        && !(self.memory_critical && self.allow_eviction_without_checkpoint)
                    {
                        let state = if agent.throttle.reason().is_some() {
                            AgentState::Throttled
                        } else {
                            agent.state
                        };
                        self.change(agent, state, "eviction_checkpoint_failed", None)?;
                        self.pressure.record_outcome(
                            Action::Evict(id.clone()),
                            false,
                            self.start.elapsed(),
                        );
                        return Ok(None);
                    }
                    // The worktree stays on disk. In an opted-in emergency we
                    // release memory even without a restore point or process state.
                    agent.stop_intent = Some(StopIntent {
                        state: AgentState::Evicted,
                        reason: if checkpoint.is_some() {
                            "memory_pressure"
                        } else {
                            "memory_emergency_no_checkpoint"
                        }
                        .into(),
                        checkpoint,
                        started: false,
                    });
                    self.put(agent.clone(), None)?;
                }
                self.queue_stop(agent, &mut flight.replies)?;
            }
            Outcome::Monitor(monitor) => {
                if agent.stop_intent.is_some() {
                    self.queue_stop(agent, &mut flight.replies)?;
                } else {
                    self.apply_monitor(agent, monitor)?;
                }
            }
            Outcome::Pressure(outcomes) => {
                if agent.stop_intent.is_some() {
                    self.queue_stop(agent, &mut flight.replies)?;
                } else {
                    self.commit_pressure(agent, outcomes);
                }
            }
            Outcome::Restore(result) => {
                let result = result?;
                self.record_restore(agent.clone(), &result)
                    .context(RESTORE_ERROR)?;
                if agent.state.treatment().requires_admission
                    && self.admission.queue_position(id).is_none()
                {
                    self.admission.submit(
                        job(&agent, self.caps.delegated_memory),
                        AdmissionSample::UNAVAILABLE,
                    )?;
                }
                return Ok(Some(result));
            }
        }
        Ok(None)
    }
}

fn restore_response(result: &RestoreOutcome) -> Reply {
    let mut response = json!({"saved": result.saved});
    if !result.preserved.is_empty() {
        response["preserved"] = json!(result
            .preserved
            .iter()
            .map(|path| {
                path.to_str()
                    .map_or_else(|| format!("{path:?}"), str::to_owned)
            })
            .collect::<Vec<_>>());
    }
    Reply::Value(response)
}

fn log_eviction_manifest(record: &OwnershipRecord) {
    const BUDGET: Duration = Duration::from_millis(150);
    const MAX_MANIFEST: usize = 1024;
    let output = vivarium_sys::run_bounded(
        Command::new("git")
            .args([
                "--no-optional-locks",
                "-c",
                "core.fsmonitor=false",
                "status",
                "--porcelain=v1",
                "--ignore-submodules=all",
            ])
            .current_dir(&record.worktree),
        BUDGET,
    );
    let Ok(mut output) = output else { return };
    if !output.status.success() {
        return;
    }
    let truncated = output.stdout.len() > MAX_MANIFEST;
    output.stdout.truncate(MAX_MANIFEST);
    let status = String::from_utf8_lossy(&output.stdout);
    let suffix = if truncated { " (truncated)" } else { "" };
    eprintln!(
        "vivarium: emergency eviction worktree status for {}: {status:?}{suffix}",
        record.agent
    );
}

/// Longest accepted RPC request id (bytes); mirrors the session-id cap.
const MAX_REQUEST_ID_LEN: usize = 128;

fn validate_request_id(request_id: Option<&str>) -> Result<(), RpcError> {
    if request_id.is_some_and(|id| id.is_empty() || id.len() > MAX_REQUEST_ID_LEN) {
        return Err(RpcError::invalid());
    }
    Ok(())
}

pub(super) fn work_error(err: &anyhow::Error) -> RpcError {
    use std::io::Write as _;
    if let Some(error) = err.downcast_ref::<RpcError>() {
        error.clone()
    } else if err.is::<Busy>() {
        RpcError::new(-32001, err.to_string())
    } else {
        // Callers only see the outer context; inner errors can name private
        // runtime state. Keep the cause chain in the daemon's own log.
        // Best effort: a failing stderr must never panic the scheduler thread.
        let _ = writeln!(std::io::stderr(), "vivarium: {err:#}");
        RpcError::domain(err.to_string())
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

/// Best-effort fill of the migration-8 boot id / cgroup inode for a new
/// Terminal launch. Read-only evidence gathering: any failure leaves the
/// fields unknown (v0.1 triple-match still applies) and never refuses.
fn fill_terminal_ownership_identity(store: &Store, record: &OwnershipRecord) {
    use std::os::unix::fs::MetadataExt;
    let boot_id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty());
    let cgroup_inode = vivarium_sys::cgroup::absolute(&record.cgroup)
        .and_then(|path| std::fs::metadata(&path).ok())
        .map(|m| m.ino());
    if boot_id.is_some() || cgroup_inode.is_some() {
        if let Err(err) =
            store.fill_ownership_identity(&record.agent, boot_id.as_deref(), cgroup_inode)
        {
            eprintln!("vivarium: cannot record ownership identity: {err}");
        }
    }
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
    check_cancelled(token)?;
    // The validated repo overlay cannot add agents or change cmd or hooks.
    let provider = config
        .agents
        .get(&agent.provider)
        .ok_or_else(|| ProviderChanged(agent.provider.clone()))?;
    if agent
        .command
        .as_ref()
        .is_some_and(|stored| stored.cmd != provider.cmd || stored.hooks != provider.hooks)
    {
        return Err(ProviderChanged(agent.provider.clone()).into());
    }
    let mut store = Store::connect(&paths.state.join("vivarium.sqlite3"))?;
    check_cancelled(token)?;
    let worktree = match &agent.worktree {
        Some(worktree) => {
            backend
                .verify_worktree(
                    &agent.repo,
                    &agent.id,
                    worktree,
                    agent.worktree_setup_required,
                )
                .context("cannot reuse the persisted worktree")?;
            worktree.clone()
        }
        None => backend
            .create_worktree(&agent.repo, &agent.id, &config.worktree.copy_untracked)
            .context("cannot create the worktree")?,
    };
    store.prepare_launch(&agent.id, &worktree)?;
    check_cancelled(token)?;
    let (shim_dir, mut argv) =
        prepare_command(&paths.runtime, &worktree, &agent.id, &config, provider)?;
    check_cancelled(token)?;
    // W-4: provider session handling. Only the providers module talks
    // to adapters. For every shipped adapter (session source
    // Unavailable, resume NotSupported) argv stays exactly the v0.1
    // argv prepared above; the decision is still recorded so the user
    // can see why the restart is a process re-run.
    let adapter = crate::providers::adapter_for(&agent.provider);
    let caller_provided = matches!(
        adapter.session().source,
        vivarium_providers::SessionIdSource::CallerProvided
    );
    type RestartRecordInput = (
        vivarium_providers::RestartKind,
        Option<vivarium_providers::ResumeUnsupported>,
        crate::providers::WorkFileStatus,
        Option<String>,
    );
    let mut restart_record: Option<RestartRecordInput> = None;
    let mut run_session_id: Option<String> = None;
    if let Some(pending) = agent.pending_restart {
        let recorded = store.latest_session_id(&agent.id)?;
        let outcome = crate::providers::resume_outcome(
            adapter.as_ref(),
            &provider.cmd,
            &worktree,
            recorded.as_deref(),
        );
        let crate::providers::RestartDecision {
            kind,
            plan,
            diagnostic,
            work_files,
            rerun_allowed,
        } = crate::providers::decide_restart(
            &outcome,
            recorded.as_deref(),
            pending.work_files,
            crate::providers::RestartPolicy::AllowProcessRerun,
        );
        eprintln!(
            "vivarium: restart {} kind={} work_files={}{}",
            agent.id,
            crate::providers::restart_kind_name(kind),
            work_files.as_str(),
            diagnostic
                .as_ref()
                .map(|diagnostic| format!(" diagnostic={diagnostic}"))
                .unwrap_or_default()
        );
        let mut resumed_session_id = None;
        match kind {
            vivarium_providers::RestartKind::SessionResume => {
                let plan = plan.expect("a session resume carries its plan");
                argv = plan.plan.argv;
                resumed_session_id = recorded.clone();
                run_session_id = recorded;
            }
            vivarium_providers::RestartKind::ProcessRerun => {
                anyhow::ensure!(rerun_allowed, "session resume required but unavailable");
                if caller_provided {
                    match crate::providers::caller_provided_launch(
                        adapter.as_ref(),
                        &provider.cmd,
                        &worktree,
                    ) {
                        Some((built, id)) => {
                            argv = built;
                            run_session_id = Some(id);
                        }
                        None => eprintln!(
                            "vivarium: caller-provided session id unavailable for {}; launching without one",
                            agent.id
                        ),
                    }
                }
            }
        }
        restart_record = Some((kind, diagnostic, work_files, resumed_session_id));
        // W-4: pending_restart is cleared only after the launch is
        // registered (inside the launch closure below), so a launch
        // that fails before registration keeps its resume context.
        check_cancelled(token)?;
    } else if caller_provided {
        match crate::providers::caller_provided_launch(adapter.as_ref(), &provider.cmd, &worktree) {
            Some((built, id)) => {
                argv = built;
                run_session_id = Some(id);
            }
            None => eprintln!(
                "vivarium: caller-provided session id unavailable for {}; launching without one",
                agent.id
            ),
        }
    }
    let (signature, _) = agent_signatures(&agent.repo, &agent.provider, provider)?;
    let binary = binary_identity(&worktree, &provider.cmd);
    let manual_max = matches!(
        agent.resource_sources.memory_max,
        ResourceSource::Cli | ResourceSource::Repo | ResourceSource::Global
    )
    .then_some(agent.memory_max);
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
                store.register_launch(
                    record,
                    &signature,
                    binary.as_ref(),
                    manual_max,
                    backend.platform().capabilities().delegated_memory,
                    backend.platform().memory_events(record),
                )?;
                *persisted = Some(record.clone());
                // The launch is registered: the restart is consumed.
                // Best effort — a clear failure must not fail a launch
                // that already persisted.
                if agent.pending_restart.is_some() {
                    if let Err(err) = store.clear_pending_restart(&agent.id) {
                        eprintln!(
                            "vivarium: cannot clear pending restart for {}: {err:#}",
                            agent.id
                        );
                    }
                }
                // v0.2 Terminal ownership evidence (best effort, never a
                // new refusal): record the boot id and pane cgroup inode
                // the launcher already knows, when they can be read.
                fill_terminal_ownership_identity(&store, record);
                // Hand the persisted launch generation to the platform so
                // the supervisor status file carries the DB generation.
                // The platform slot dir is runtime/p/agent-<id>; a missing
                // dir (non-Linux backends, tests) keeps the slot's own
                // generation and the status file still matches the slot.
                if let Ok(current) = store.agent(&record.agent) {
                    if let Some(seq) = current.launch.map(|launch| launch.seq) {
                        // W-4: persist this launch's session id and
                        // restart decision alongside the launch row.
                        // Best effort, like the ownership evidence above:
                        // a recording failure must not fail a launch that
                        // v0.1 would have completed.
                        if let Some(session_id) = &run_session_id {
                            if let Err(err) =
                                store.record_session_id(seq, &record.agent, session_id)
                            {
                                eprintln!(
                                    "vivarium: cannot record session id for {}: {err:#}",
                                    record.agent
                                );
                            }
                        }
                        if let Some((kind, diagnostic, work_files, resumed)) = &restart_record {
                            if let Err(err) = store.record_restart(
                                seq,
                                &record.agent,
                                *kind,
                                diagnostic.as_ref(),
                                *work_files,
                                resumed.as_deref(),
                            ) {
                                eprintln!(
                                    "vivarium: cannot record restart for {}: {err:#}",
                                    record.agent
                                );
                            }
                        }
                        let slot_dir = paths
                            .runtime
                            .join("p")
                            .join(format!("agent-{}", record.agent));
                        if slot_dir.is_dir() {
                            let _ = std::fs::write(
                                slot_dir.join(vivarium_sys::supervise::GENERATION_HANDOFF),
                                seq.to_string(),
                            );
                        }
                    }
                }
                check_cancelled(token)
            },
        )
        .context("failed to start the agent")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::tests::{blocked_launch, eviction_fixture, paths, row, FakePlatform};
    use super::*;
    use crate::store::UsageSource;

    #[test]
    fn terminal_identity_fill_rejects_escaping_cgroup_paths() {
        for cgroup in ["/../../tmp", "/user.slice/../../etc"] {
            let dir = tempfile::TempDir::new().unwrap();
            let paths = paths(&dir);
            paths.prepare().unwrap();
            let engine = Engine::new(FakePlatform::default(), paths).unwrap();
            let agent = AgentId("a3f2".into());
            engine
                .store
                .record_in_place_ownership(
                    &agent,
                    1,
                    "nonce",
                    "boot",
                    4242,
                    99,
                    "/user.slice/user-1000.slice/vivarium.slice/agent-a3f2.scope",
                    "codex",
                    "sig",
                )
                .unwrap();
            let record = OwnershipRecord {
                agent: agent.clone(),
                owner_token: "tok".into(),
                tmux_socket: "s".into(),
                tmux_session: "sess".into(),
                root_pid: 4242,
                root_start_ticks: 99,
                cgroup: cgroup.into(),
                worktree: dir.path().to_owned(),
            };
            fill_terminal_ownership_identity(&engine.store, &record);
            let fields = engine.store.ownership_fields(&agent).unwrap().unwrap();
            assert_eq!(fields.cgroup_inode, None, "{cgroup}");
        }
    }

    fn sample() -> crate::store::Sample {
        crate::store::Sample {
            peak_bytes: 128 * MB,
            cpu_usec: 42,
            memory_source: UsageSource::Cgroup,
            cpu_source: UsageSource::Cgroup,
        }
    }

    fn allow_history_retry(engine: &mut Engine<FakePlatform>) {
        let retry_at = engine.pending_history.front().unwrap().retry_at;
        engine.start = Instant::now() - retry_at - Duration::from_secs(1);
        engine.submit_pending_history(engine.start.elapsed());
        engine.await_work();
    }

    #[test]
    fn history_queue_survives_monitor_saturation_and_deduplicates_sessions() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        let mut engine = Engine::new(FakePlatform::default(), paths).unwrap();
        let agent = row(dir.path());

        for _ in 0..MONITOR_CAPACITY {
            engine
                .workers
                .submit(Box::new(|_| Completion::History), Lane::Monitor)
                .unwrap();
        }
        engine.save_legacy_history(&agent, sample()).unwrap();
        engine.save_legacy_history(&agent, sample()).unwrap();
        assert_eq!(engine.pending_history.len(), 1);
        engine.await_work();
        allow_history_retry(&mut engine);

        let signature = CommandSignature::new(&agent.repo, &["codex".into()]);
        let key = signature_string(&signature).unwrap();
        assert_eq!(engine.store.samples(&key).unwrap().len(), 1);
        engine.save_legacy_history(&agent, sample()).unwrap();
        engine.await_work();
        assert_eq!(engine.store.samples(&key).unwrap().len(), 1);
        assert_eq!(engine.pending_history_ids.len(), 0);
    }

    #[test]
    fn history_retries_after_a_transient_database_failure() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        let mut engine = Engine::new(FakePlatform::default(), paths.clone()).unwrap();
        let agent = row(dir.path());
        let database = rusqlite::Connection::open(paths.state.join("vivarium.sqlite3")).unwrap();
        database
            .execute_batch(
                "CREATE TRIGGER reject_history BEFORE INSERT ON history
                 BEGIN SELECT RAISE(ABORT, 'temporary database failure'); END;",
            )
            .unwrap();

        engine.save_legacy_history(&agent, sample()).unwrap();
        engine.await_work();
        assert_eq!(engine.pending_history.front().unwrap().attempts, 1);
        database
            .execute_batch("DROP TRIGGER reject_history;")
            .unwrap();

        allow_history_retry(&mut engine);

        let signature = CommandSignature::new(&agent.repo, &["codex".into()]);
        assert_eq!(
            engine
                .store
                .samples(&signature_string(&signature).unwrap())
                .unwrap()
                .len(),
            1
        );
        assert!(engine.pending_history.is_empty());
    }

    #[test]
    fn persistent_history_failure_is_bounded_reported_and_retained_until_recovery() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        let mut engine = Engine::new(FakePlatform::default(), paths.clone()).unwrap();
        let agent = row(dir.path());
        let database = rusqlite::Connection::open(paths.state.join("vivarium.sqlite3")).unwrap();
        database
            .execute_batch(
                "CREATE TRIGGER reject_history BEFORE INSERT ON history
                 BEGIN SELECT RAISE(ABORT, 'persistent database failure'); END;",
            )
            .unwrap();

        engine.save_legacy_history(&agent, sample()).unwrap();
        engine.await_work();
        for _ in 1..HISTORY_RETRY_LIMIT {
            allow_history_retry(&mut engine);
        }
        let retained = engine.pending_history.front().unwrap();
        assert!(retained.failed);
        assert_eq!(retained.attempts, HISTORY_RETRY_LIMIT);
        assert_eq!(engine.history_failures, 1);
        assert_eq!(engine.pending_history.len(), 1);

        database
            .execute_batch("DROP TRIGGER reject_history;")
            .unwrap();
        allow_history_retry(&mut engine);

        let signature = CommandSignature::new(&agent.repo, &["codex".into()]);
        assert_eq!(
            engine
                .store
                .samples(&signature_string(&signature).unwrap())
                .unwrap()
                .len(),
            1
        );
        assert!(engine.pending_history.is_empty());
    }

    fn running_launch(engine: &mut Engine<FakePlatform>, repo: &Path) -> Agent {
        let mut agent = row(repo);
        agent.state = AgentState::Starting;
        engine.store.save(&agent, None).unwrap();
        engine
            .store
            .register_launch(
                agent.ownership.as_ref().unwrap(),
                "finished-agent",
                None,
                None,
                true,
                None,
            )
            .unwrap();
        agent = engine.store.agent(&agent.id).unwrap();
        agent.state = AgentState::Running;
        engine.put(agent.clone(), None).unwrap();
        agent
    }

    fn finish_launch(engine: &mut Engine<FakePlatform>, mut agent: Agent, sample: FinishedSample) {
        agent.ownership = None;
        engine
            .change_with_history(
                agent,
                AgentState::Done,
                "session_ended",
                None,
                Some(sample),
                None,
            )
            .unwrap();
    }

    fn clean_launch_sample() -> FinishedSample {
        FinishedSample {
            outcome: SampleOutcome::Clean,
            peak: Some(600),
            cpu: Some(95),
            limit: Some(1000),
            finished_at: 123,
        }
    }

    #[test]
    fn finished_history_retries_and_keeps_first_durable_sample_across_replay_and_restart() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        let mut engine = Engine::new(FakePlatform::default(), paths.clone()).unwrap();
        let agent = running_launch(&mut engine, dir.path());
        let launch = agent.launch.as_ref().unwrap().seq;
        let db = rusqlite::Connection::open(paths.state.join("vivarium.sqlite3")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_history BEFORE INSERT ON history
             BEGIN SELECT RAISE(ABORT, 'temporary database failure'); END;",
        )
        .unwrap();

        let sample = clean_launch_sample();
        finish_launch(&mut engine, agent.clone(), sample);
        engine.await_work();
        assert_eq!(
            engine.store.agent(&agent.id).unwrap().state,
            AgentState::Done
        );
        assert!(engine.store.samples("finished-agent").unwrap().is_empty());
        assert_eq!(engine.pending_history.front().unwrap().attempts, 1);
        db.execute_batch("DROP TRIGGER reject_history").unwrap();
        allow_history_retry(&mut engine);
        assert!(engine.pending_history_ids.is_empty());

        let duplicate = FinishedSample {
            outcome: SampleOutcome::OomKilled,
            peak: Some(900),
            ..sample
        };
        finish_launch(&mut engine, agent.clone(), duplicate);
        drop(engine);
        let mut engine = Engine::new(FakePlatform::default(), paths).unwrap();
        finish_launch(&mut engine, agent, duplicate);

        let mut query = db
            .prepare(
                "SELECT peak_bytes, cpu_usec, memory_source, cpu_source,
                        outcome, launch_seq, memory_limit, finished_at, sample_id
                 FROM history WHERE signature = 'finished-agent'",
            )
            .unwrap();
        let mut rows = query.query([]).unwrap();
        let stored = rows.next().unwrap().unwrap();
        assert_eq!(stored.get::<_, u64>(0).unwrap(), 600);
        assert_eq!(stored.get::<_, u64>(1).unwrap(), 95);
        assert_eq!(stored.get::<_, String>(2).unwrap(), "cgroup");
        assert_eq!(stored.get::<_, String>(3).unwrap(), "cgroup");
        assert_eq!(stored.get::<_, String>(4).unwrap(), "clean");
        assert_eq!(stored.get::<_, i64>(5).unwrap(), launch);
        assert_eq!(stored.get::<_, String>(6).unwrap(), "1000");
        assert_eq!(stored.get::<_, i64>(7).unwrap(), 123);
        assert_eq!(
            stored.get::<_, String>(8).unwrap(),
            FinishedSample::sample_id(launch)
        );
        assert!(rows.next().unwrap().is_none());
    }

    #[test]
    fn restart_retries_pending_finished_history_and_clears_it_after_insert() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        let mut engine = Engine::new(FakePlatform::default(), paths.clone()).unwrap();
        let agent = running_launch(&mut engine, dir.path());
        let launch = agent.launch.as_ref().unwrap().seq;
        let db = rusqlite::Connection::open(paths.state.join("vivarium.sqlite3")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_history BEFORE INSERT ON history
             BEGIN SELECT RAISE(ABORT, 'temporary database failure'); END;",
        )
        .unwrap();

        finish_launch(&mut engine, agent.clone(), clean_launch_sample());
        engine.await_work();
        assert_eq!(engine.pending_history.len(), 1);
        assert_eq!(engine.store.pending_history(1).unwrap(), [launch]);
        drop(engine);

        let mut engine = Engine::new(FakePlatform::default(), paths.clone()).unwrap();
        engine.await_work();
        let terminal = engine.store.agent(&agent.id).unwrap();
        assert_eq!(terminal.state, AgentState::Done);
        assert!(terminal.launch.is_none());
        assert!(engine.store.samples("finished-agent").unwrap().is_empty());
        assert_eq!(engine.pending_history.front().unwrap().attempts, 1);
        assert_eq!(engine.store.pending_history(1).unwrap(), [launch]);

        db.execute_batch("DROP TRIGGER reject_history").unwrap();
        allow_history_retry(&mut engine);
        assert!(engine.pending_history_ids.is_empty());
        assert!(engine.store.pending_history(1).unwrap().is_empty());
        drop(engine);

        let engine = Engine::new(FakePlatform::default(), paths).unwrap();
        let samples = engine.store.samples("finished-agent").unwrap();
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].peak_bytes, 600);
        assert!(engine.pending_history_ids.is_empty());
    }

    #[test]
    fn history_backlog_has_a_fixed_memory_limit() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        let mut engine = Engine::new(FakePlatform::default(), paths).unwrap();
        let (release, blocked) = mpsc::channel::<()>();
        let blocked = Arc::new(Mutex::new(blocked));
        for _ in 0..MONITOR_CAPACITY {
            let blocked = blocked.clone();
            engine
                .workers
                .submit(
                    Box::new(move |_| {
                        let _ = blocked.lock().unwrap().recv();
                        Completion::History
                    }),
                    Lane::Monitor,
                )
                .unwrap();
        }
        for index in 0..=HISTORY_PENDING_CAPACITY {
            let mut agent = row(dir.path());
            agent.id = AgentId(format!("agent-{index}"));
            if let Some(record) = &mut agent.ownership {
                record.agent = agent.id.clone();
            }
            let result = engine.save_legacy_history(&agent, sample());
            if index == HISTORY_PENDING_CAPACITY {
                assert!(result.is_err());
                assert!(!engine.pending_history_ids.contains("agent-256:90123:10"));
            } else {
                result.unwrap();
            }
        }
        assert_eq!(engine.pending_history.len(), HISTORY_PENDING_CAPACITY);
        assert_eq!(engine.pending_history_ids.len(), HISTORY_PENDING_CAPACITY);
        assert_eq!(engine.history_failures, 1);

        let agent = running_launch(&mut engine, dir.path());
        let launch = agent.launch.as_ref().unwrap().seq;
        let db = rusqlite::Connection::open(engine.paths.state.join("vivarium.sqlite3")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_history BEFORE INSERT ON history
             BEGIN SELECT RAISE(ABORT, 'temporary database failure'); END;",
        )
        .unwrap();
        finish_launch(&mut engine, agent, clean_launch_sample());
        assert_eq!(engine.pending_history_ids.len(), HISTORY_PENDING_CAPACITY);
        assert!(!engine
            .pending_history_ids
            .contains(&FinishedSample::sample_id(launch)));
        assert_eq!(engine.store.pending_history(1).unwrap(), [launch]);

        drop(release);
        engine.await_work();
    }

    #[test]
    fn failed_launch_completion_reconciles_an_unowned_start_and_answers_callers() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        let mut engine = Engine::new(FakePlatform::default(), paths).unwrap();
        let mut agent = row(dir.path());
        agent.state = AgentState::Starting;
        agent.ownership = None;
        let id = agent.id.clone();
        engine.put(agent.clone(), None).unwrap();
        engine
            .admission
            .recover(job(&agent, true), Metric::Unavailable)
            .unwrap();
        let (reply, launched) = mpsc::channel();
        engine
            .submit(id.clone(), Work::Launch, |_, _| {
                Outcome::Launch(
                    Err(anyhow!("launch failed before spawning")),
                    None,
                    Ownership::Unknown,
                )
            })
            .unwrap()
            .replies
            .push(reply);
        let (reply, event) = mpsc::channel();
        engine.dispatch(1, "event", json!({"id":id,"kind":"running"}), reply);
        // Force the apply guard to fail while the durable row is still Starting.
        engine.agents.get_mut(&id).unwrap().state = AgentState::Queued;
        engine.await_work();
        for response in [launched, event] {
            let err = response.try_recv().unwrap().unwrap_err();
            assert_eq!(err.message, "agent changed during background work");
        }
        let durable = engine.store.agent(&id).unwrap();
        assert_eq!(durable.state, AgentState::Error);
        assert_eq!(durable.reason.as_deref(), Some("launch_interrupted"));
        assert!(!engine.admission.update_usage(&id, Metric::Unavailable));
        assert!(!engine.flights.contains_key(&id));
    }

    #[test]
    fn failed_owned_launch_completion_recovers_with_monitoring() {
        let dir = tempfile::TempDir::new().unwrap();
        let (mut engine, _, id, release) = blocked_launch(&dir);
        engine.agents.get_mut(&id).unwrap().state = AgentState::Queued;
        release.send(()).unwrap();
        engine.await_work();
        let durable = engine.store.agent(&id).unwrap();
        assert_eq!(durable.state, AgentState::Running);
        assert_eq!(durable.reason.as_deref(), Some("launch_recovered"));
        assert!(engine.admission.update_usage(&id, Metric::Unavailable));
    }

    #[test]
    fn third_tick_reconciles_a_start_with_no_flight() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        let mut engine = Engine::new(FakePlatform::default(), paths).unwrap();
        let mut agent = row(dir.path());
        agent.state = AgentState::Starting;
        agent.ownership = None;
        engine
            .admission
            .recover(job(&agent, true), Metric::Unavailable)
            .unwrap();
        engine.put(agent.clone(), None).unwrap();
        for tick in [0, 1] {
            engine.tick_at(Duration::from_secs(tick)).unwrap();
            assert_eq!(engine.get(&agent.id).unwrap().state, AgentState::Starting);
        }
        engine.tick_at(Duration::from_secs(2)).unwrap();
        assert_eq!(engine.get(&agent.id).unwrap().state, AgentState::Error);
        assert!(!engine
            .admission
            .update_usage(&agent.id, Metric::Unavailable));
    }

    #[test]
    fn stopping_an_unowned_orphan_releases_its_admission_reservation() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        let mut engine = Engine::new(FakePlatform::default(), paths).unwrap();
        let mut agent = row(dir.path());
        agent.state = AgentState::Starting;
        agent.ownership = None;
        engine
            .admission
            .recover(job(&agent, true), Metric::Unavailable)
            .unwrap();
        engine.put(agent.clone(), None).unwrap();
        let (reply, stopped) = mpsc::channel();
        engine.dispatch(1, "stop", json!({"id":agent.id}), reply);
        assert!(
            matches!(stopped.try_recv(), Ok(Ok(Reply::Value(value))) if value["state"] == "Done")
        );
        assert!(!engine
            .admission
            .update_usage(&agent.id, Metric::Unavailable));
    }

    #[test]
    fn full_lifecycle_queue_returns_busy_and_stop_still_completes() {
        let dir = tempfile::TempDir::new().unwrap();
        let (mut engine, _, id, release) = blocked_launch(&dir);
        release.send(()).unwrap();
        engine.await_work();
        let capacity = engine.workers.lifecycle.capacity;
        let (release, blocked) = mpsc::channel::<()>();
        let blocked = Arc::new(Mutex::new(blocked));
        for _ in 0..capacity {
            let blocked = blocked.clone();
            engine
                .workers
                .submit(
                    Box::new(move |_| {
                        // Disconnecting the channel at the end releases every task.
                        let _ = blocked.lock().unwrap().recv();
                        Completion::History
                    }),
                    Lane::Lifecycle,
                )
                .unwrap();
        }
        let (reply, run) = mpsc::channel();
        engine.dispatch(
            1,
            "run",
            json!({"agent":"codex","repo":dir.path(),"priority":"background"}),
            reply,
        );
        let err = run.try_recv().unwrap().unwrap_err();
        assert_eq!(err.code, -32001);
        assert_eq!(err.message, "vivarium daemon is busy, retry");
        let (reply, stop) = mpsc::channel();
        engine.dispatch(2, "stop", json!({"id":id}), reply);
        while engine.flights.contains_key(&id) {
            engine.await_completion();
        }
        assert!(matches!(stop.try_recv(), Ok(Ok(Reply::Value(value))) if value["state"] == "Done"));
        assert_eq!(engine.workers.lifecycle.pending, capacity);
        drop(release);
        engine.await_work();
        assert_eq!(engine.workers.pending(), 0);
    }

    #[test]
    fn full_monitor_queue_skips_the_tick_and_retries_sampling() {
        let dir = tempfile::TempDir::new().unwrap();
        let (mut engine, _, id, release) = blocked_launch(&dir);
        release.send(()).unwrap();
        engine.await_work();
        for _ in 0..MONITOR_CAPACITY {
            engine
                .workers
                .submit(Box::new(|_| Completion::History), Lane::Monitor)
                .unwrap();
        }
        engine.tick_at(Duration::ZERO).unwrap();
        assert!(!engine.flights.contains_key(&id));
        engine.await_work();
        engine.tick_at(SAMPLE_INTERVAL).unwrap();
        assert!(matches!(engine.flights[&id].kind, Work::Monitor));
        engine.await_work();
    }

    #[test]
    fn queued_checkpointed_eviction_upgrades_to_done() {
        let dir = tempfile::TempDir::new().unwrap();
        let (mut engine, _, id) = eviction_fixture(&dir, false);
        for _ in 0..STOP_CAPACITY {
            engine
                .workers
                .submit(Box::new(|_| Completion::History), Lane::Stop)
                .unwrap();
        }
        let mut agent = engine.get(&id).unwrap();
        engine.store.snapshot(&id, 1, &timestamp()).unwrap();
        agent.stop_intent = Some(StopIntent {
            state: AgentState::Evicted,
            reason: "memory_pressure".into(),
            checkpoint: Some(1),
            started: false,
        });
        engine.put(agent.clone(), None).unwrap();
        engine.queue_stop(agent, &mut Vec::new()).unwrap();
        assert!(!engine.flights.contains_key(&id));
        let intent = engine.store.agent(&id).unwrap().stop_intent.unwrap();
        assert_eq!(
            (intent.state, intent.checkpoint),
            (AgentState::Evicted, Some(1))
        );

        let (reply, stopped) = mpsc::channel();
        engine.dispatch(1, "stop", json!({"id":id}), reply);
        let intent = engine.store.agent(&id).unwrap().stop_intent.unwrap();
        assert_eq!(
            (intent.state, intent.checkpoint),
            (AgentState::Done, Some(1))
        );
        assert!(stopped.try_recv().is_err());
        engine.await_work();
        engine.tick_at(SAMPLE_INTERVAL).unwrap();
        engine.await_work();
        assert!(
            matches!(stopped.try_recv(), Ok(Ok(Reply::Value(value))) if value["state"] == "Done")
        );
        assert!(engine.admission.queue_position(&id).is_none());
    }

    #[test]
    fn queued_emergency_eviction_is_cancelled_when_pressure_clears() {
        let dir = tempfile::TempDir::new().unwrap();
        let (mut engine, _, id) = eviction_fixture(&dir, true);
        for _ in 0..STOP_CAPACITY {
            engine
                .workers
                .submit(Box::new(|_| Completion::History), Lane::Stop)
                .unwrap();
        }
        let mut agent = engine.get(&id).unwrap();
        agent.stop_intent = Some(StopIntent {
            state: AgentState::Evicted,
            reason: "memory_emergency_no_checkpoint".into(),
            checkpoint: None,
            started: false,
        });
        engine.put(agent.clone(), None).unwrap();
        engine.queue_stop(agent, &mut Vec::new()).unwrap();
        assert!(!engine.flights.contains_key(&id));
        // A queued intention may reflect a prior critical sample. Only the
        // stop worker's fresh sample decides if it can terminate.
        engine.memory_critical = true;
        engine.await_work();
        engine
            .retry_stop(engine.get(&id).unwrap(), SAMPLE_INTERVAL)
            .unwrap();
        engine.await_work();
        let agent = engine.get(&id).unwrap();
        assert!(agent.ownership.is_some());
        assert!(agent.stop_intent.is_none());
        assert_eq!(agent.state, AgentState::Running);
        assert_eq!(
            agent.reason.as_deref(),
            Some("emergency_eviction_cancelled")
        );
    }

    #[test]
    fn snapshot_published_before_deadline_is_processed_even_if_drained_afterwards() {
        let dir = tempfile::TempDir::new().unwrap();
        let (mut engine, _, id) = eviction_fixture(&dir, false);
        engine.start_eviction(&id).unwrap();
        let deadline = engine.flights[&id].eviction.as_ref().unwrap().deadline;
        let completion = engine
            .workers
            .completions
            .recv_timeout(Duration::from_secs(1))
            .unwrap();
        assert!(
            matches!(&completion.1, Completion::Agent(_, _, finished_at, outcome)
            if *finished_at < deadline && matches!(outcome.as_ref(), Outcome::Evict(Ok(1))))
        );
        // Put the work already published back on the receive queue and let
        // the scheduler wake after the eviction's deadline.
        let (publish, pending) = mpsc::channel();
        let workers = std::mem::replace(&mut engine.workers.completions, pending);
        publish.send(completion).unwrap();
        engine.drain_work(deadline + Duration::from_millis(1));
        engine.workers.completions = workers;
        engine.await_work();

        assert!(engine.store.has_snapshot(&id, 1).unwrap());
        assert_eq!(engine.get(&id).unwrap().state, AgentState::Evicted);
    }

    #[test]
    fn full_stop_pool_preserves_the_intent_and_waiter_until_retry() {
        let dir = tempfile::TempDir::new().unwrap();
        let (mut engine, _, id, release) = blocked_launch(&dir);
        release.send(()).unwrap();
        engine.await_work();
        for _ in 0..STOP_CAPACITY {
            engine
                .workers
                .submit(Box::new(|_| Completion::History), Lane::Stop)
                .unwrap();
        }
        let (reply, stopped) = mpsc::channel();
        engine.dispatch(1, "stop", json!({"id":id}), reply);
        assert!(matches!(stopped.try_recv(), Err(mpsc::TryRecvError::Empty)));
        assert!(engine.store.agent(&id).unwrap().stop_intent.is_some());
        assert!(!engine.flights.contains_key(&id));
        engine.await_work();
        engine.tick_at(SAMPLE_INTERVAL).unwrap();
        engine.await_work();
        assert!(
            matches!(stopped.try_recv(), Ok(Ok(Reply::Value(value))) if value["state"] == "Done")
        );
        assert!(!engine.deferred_stops.contains_key(&id));
    }

    #[test]
    fn stop_waits_for_restore_completion_even_when_restore_fails() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        let mut engine = Engine::new(FakePlatform::default(), paths).unwrap();
        let mut agent = row(dir.path());
        agent.state = AgentState::Error;
        agent.ownership = None;
        engine.put(agent.clone(), None).unwrap();
        engine
            .submit(agent.id.clone(), Work::Restore, |_, _| {
                Outcome::Restore(Err(anyhow!("restore failed")))
            })
            .unwrap();
        let (reply, stopped) = mpsc::channel();
        engine.dispatch(1, "stop", json!({"id":agent.id}), reply);
        assert!(matches!(stopped.try_recv(), Err(mpsc::TryRecvError::Empty)));
        engine.await_work();
        assert!(
            matches!(stopped.try_recv(), Ok(Ok(Reply::Value(value))) if value["state"] == "Done")
        );
    }

    #[test]
    fn scheduler_slow_step_budget_and_rate_limit() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        let mut engine = Engine::new(FakePlatform::default(), paths).unwrap();
        let slow = SLOW_STEP + Duration::from_millis(1);
        engine.log_slow_step("test", SLOW_STEP, Duration::ZERO);
        assert_eq!(engine.last_slow_step, None);
        engine.log_slow_step("test", slow, Duration::ZERO);
        engine.log_slow_step("test", slow, SAMPLE_INTERVAL);
        assert_eq!(engine.last_slow_step, Some(Duration::ZERO));
        engine.log_slow_step("test", slow, SLOW_STEP_LOG_INTERVAL);
        assert_eq!(engine.last_slow_step, Some(SLOW_STEP_LOG_INTERVAL));
    }

    #[test]
    fn stale_completion_cannot_replace_current_launch() {
        let dir = tempfile::TempDir::new().unwrap();
        let (mut engine, _, id, release) = blocked_launch(&dir);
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

    #[test]
    fn failed_launch_before_registration_keeps_pending_restart() {
        // M-4 regression: pending_restart must survive a launch that
        // fails before registration, and clear only once a launch is
        // actually registered.
        let dir = tempfile::TempDir::new().unwrap();
        let (mut engine, _backend, id) = eviction_fixture(&dir, false);
        engine.start_eviction(&id).unwrap();
        engine.await_work();
        assert!(
            engine.store.agent(&id).unwrap().pending_restart.is_some(),
            "eviction must leave a pending restart"
        );
        // Reject the registration write, like
        // failed_registration_prevents_launch_and_releases_reservation.
        let database = paths(&dir).state.join("vivarium.sqlite3");
        let db = rusqlite::Connection::open(&database).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_registration BEFORE UPDATE ON agents
             WHEN json_extract(new.record, '$.reason') = 'launch_prepared'
             BEGIN SELECT RAISE(ABORT, 'registration rejected'); END;",
        )
        .unwrap();
        drop(db);

        engine.tick().unwrap();
        engine.await_work();
        assert!(
            engine.store.agent(&id).unwrap().pending_restart.is_some(),
            "launch failed before registration: resume context must survive"
        );

        let db = rusqlite::Connection::open(&database).unwrap();
        db.execute_batch("DROP TRIGGER reject_registration;")
            .unwrap();
        drop(db);
        let (reply, done) = mpsc::channel();
        engine.dispatch(1, "resume", json!({"id": id}), reply);
        engine.await_work();
        assert!(
            matches!(done.try_recv(), Ok(Ok(Reply::Value(value))) if value["state"] == "Running"),
            "resume after fixing registration must relaunch"
        );
        assert_eq!(
            engine.store.agent(&id).unwrap().pending_restart,
            None,
            "registered launch consumes the pending restart"
        );
    }
}
