//! Launch/stop/restore completion application.

use super::*;

pub(super) struct Eviction {
    pub(super) deadline: Duration,
    pub(super) applied_control: Arc<AtomicU8>,
}

impl<B: Backend> Engine<B> {
    pub(crate) fn launch_reply(&mut self, view: AgentView, reply: Responder) {
        match self.flights.get_mut(&view.id) {
            Some(flight) if flight.kind == Work::Launch && flight.superseded.is_none() => {
                flight.replies.push(reply);
            }
            _ => {
                let _ = reply.send(Ok(Reply::Value(json!(view))));
            }
        }
    }

    pub(crate) fn drain_work(&mut self, now: Duration) {
        while let Ok((lane, completion)) = self.workers.completions.try_recv() {
            self.receive_work(lane, completion);
        }
        self.expire_evictions(now);
    }

    #[cfg(test)]
    pub(crate) fn await_work(&mut self) {
        while self.workers.pending() != 0 {
            self.await_completion();
        }
    }

    #[cfg(test)]
    pub(crate) fn await_completion(&mut self) {
        let (lane, completion) = self
            .workers
            .completions
            .recv_timeout(Duration::from_secs(1))
            .expect("worker completion");
        self.receive_work(lane, completion);
    }

    pub(crate) fn receive_work(&mut self, lane: Lane, completion: Completion) {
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

    pub(crate) fn next_generation(&mut self, id: &AgentId) -> u64 {
        let generation = self.generations.entry(id.clone()).or_default();
        *generation += 1;
        *generation
    }

    pub(crate) fn submit(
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

    pub(crate) fn start_launch(&mut self, agent: Agent) -> Result<()> {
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

    pub(crate) fn request_stop(&mut self, id: &AgentId, reply: Responder) -> Result<()> {
        let mut agent = match self.get(id) {
            Ok(agent) => agent,
            // D1: exec/spawn ids live outside the agents map (exec =
            // reservation + ownership row, spawn = recovered worker).
            // Route them to the identity-gated fallback instead of
            // failing "agent not found".
            Err(_) => return self.request_stop_fallback(id, reply),
        };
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

    /// D1 fallback for ids outside the agents map: DaemonSpawn via
    /// the recovered worker table, InPlaceExec via its persisted
    /// reservation + ownership row. Identity (pid/ticks/boot/nonce
    /// environ + scope cgroup inode) must verify before any kill;
    /// mismatch is a clear refusal, never a bare-pid signal. The
    /// reservation is released only by reconcile on confirmed end
    /// (queued, never-launched execs are cancelled directly).
    fn request_stop_fallback(&mut self, id: &AgentId, reply: Responder) -> Result<()> {
        use vivarium_core::runtime_model::ReservationState;
        if let Some(view) = self.stop_spawn_for_agent(id).map_err(anyhow::Error::from)? {
            let _ = reply.send(Ok(Reply::Value(view)));
            return Ok(());
        }
        let reservation_id = format!("exec-{id}");
        let Some(record) = self
            .store
            .reservation(&reservation_id)
            .map_err(anyhow::Error::from)?
        else {
            bail!("agent not found");
        };
        if record.state.is_terminal() {
            bail!("exec reservation already {}", record.state.as_str());
        }
        let fields = self
            .store
            .ownership_fields(id)
            .map_err(public_error)?
            .ok_or_else(|| anyhow::anyhow!("agent not found"))?;
        let view = self
            .exec_views()
            .into_iter()
            .find(|view| &view.id == id)
            .map(|view| json!(view));
        match record.state {
            ReservationState::Queued
            | ReservationState::Reserved
            | ReservationState::CapacityLost
            | ReservationState::Requested => {
                // Never launched: no workload exists to kill.
                self.admission.cancel(id);
                let now = chrono::Utc::now().timestamp();
                let mut current = record.clone();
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
                            eprintln!("vivarium: cannot release stopped exec reservation: {err}");
                            break;
                        }
                    }
                }
                self.admission.finish(id);
            }
            ReservationState::Starting | ReservationState::Active => {
                // D1-F: root may already have exited while children
                // keep running in the scope. Kill via the owned
                // cgroup when (identity matches and the inode does
                // not mismatch) OR (root is positively gone on this
                // boot and the recorded inode still matches the
                // live scope directory). Unknown/mismatched inode
                // on the gone path stays a refusal; never pid-signal.
                let effective = match fields.cgroup.as_deref() {
                    Some(cgroup) if !cgroup.is_empty() => cgroup.to_owned(),
                    _ => vivarium_sys::cgroup::agent_scope_path(
                        &self.startup_slice,
                        &vivarium_sys::tmux::unit(&fields.agent),
                    )
                    .ok_or_else(|| anyhow::anyhow!("exec cgroup unknown: refusing to stop {id}"))?,
                };
                let live_inode = vivarium_sys::cgroup::inode_of(&effective).map(|i| i as i64);
                let inode_match =
                    fields.cgroup_inode.is_some() && fields.cgroup_inode == live_inode;
                let inode_mismatch =
                    fields.cgroup_inode.is_some() && fields.cgroup_inode != live_inode;
                let identity_ok =
                    super::super::exec::exec_identity_matches(&fields) && !inode_mismatch;
                let gone_ok = super::super::exec::exec_client_gone(&fields) && inode_match;
                if !identity_ok && !gone_ok {
                    bail!("exec identity mismatch: refusing to stop {id}");
                }
                self.backend.kill_cgroup(&effective)?;
                // No release here: reconcile_execs releases only on
                // confirmed end (root gone + scope empty/absent).
            }
            _ => {}
        }
        if let Some(view) = view {
            let _ = reply.send(Ok(Reply::Value(view)));
        }
        Ok(())
    }

    pub(crate) fn queue_stop(&mut self, agent: Agent, replies: &mut Vec<Responder>) -> Result<()> {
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

    pub(crate) fn retry_stop(&mut self, agent: Agent, now: Duration) -> Result<()> {
        if self
            .stop_retry
            .get(&agent.id)
            .is_some_and(|(next, _)| now < *next)
        {
            return Ok(());
        }
        self.queue_stop(agent, &mut Vec::new())
    }

    pub(crate) fn start_stop(&mut self, agent: Agent) -> Result<&mut Flight> {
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

    pub(crate) fn start_eviction(&mut self, id: &AgentId) -> Result<()> {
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

    pub(crate) fn expire_evictions(&mut self, now: Duration) {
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

    pub(crate) fn start_monitor(&mut self, agent: Agent) -> Result<()> {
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

    pub(crate) fn start_pressure(&mut self, id: &AgentId, actions: Vec<Action>) -> Result<()> {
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

    pub(crate) fn start_restore(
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

    pub(crate) fn defer_restore(&mut self, id: &AgentId) {
        self.restore_retries
            .insert(id.clone(), self.start.elapsed() + RESTORE_RETRY_DELAY);
    }

    pub(crate) fn retry_pending_restore(&mut self, now: Duration) {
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

    pub(crate) fn agent_response(&self, id: &AgentId) -> Response {
        self.get(id)
            .map(|agent| Reply::Value(json!(self.view(&agent))))
            .map_err(public_error)
    }

    pub(crate) fn reconcile_agent(&mut self, id: &AgentId) -> Result<()> {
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

    pub(crate) fn reconcile_orphaned_starts(&mut self) {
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

    pub(crate) fn complete_work(
        &mut self,
        id: &AgentId,
        generation: u64,
        outcome: Outcome,
    ) -> Result<()> {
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

    pub(crate) fn apply_completion(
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
                    && !self.admission.is_admitted(id)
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
