use std::io::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use vivarium_core::pressure::{
    Action, AgentPressure, Level, MemoryStage, PressureLevels, PressureSample,
};

use vivarium_core::{PressureControls, Psi, PsiResource};

use super::work::{check_cancelled, verify, Work};

use super::*;
use crate::store::{Sample, UsageSource};

impl Throttle {
    pub(super) fn from_reason(reason: Option<&str>) -> Self {
        Self {
            memory_high: reason == Some("memory_high"),
            cpu_freeze: reason == Some("cpu_freeze"),
        }
    }

    pub(super) fn reason(self) -> Option<&'static str> {
        match (self.memory_high, self.cpu_freeze) {
            (true, false) => Some("memory_high"),
            (false, true) => Some("cpu_freeze"),
            (true, true) => Some("memory_high,cpu_freeze"),
            (false, false) => None,
        }
    }
}

impl Agent {
    pub(super) fn verified_state(&self, reason: &'static str) -> (AgentState, &'static str) {
        self.throttle
            .reason()
            .map_or((AgentState::Running, reason), |cause| {
                (AgentState::Throttled, cause)
            })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ControlStatus {
    Gone,
    Degraded,
}

#[derive(Hash, PartialEq, Eq)]
pub(super) struct FailureKey {
    agent: AgentId,
    errno: Option<i32>,
    action: Option<&'static str>,
}

fn errno(err: &anyhow::Error) -> Option<i32> {
    err.chain()
        .find_map(|source| source.downcast_ref::<std::io::Error>()?.raw_os_error())
}

fn control_status(errno: Option<i32>) -> Option<ControlStatus> {
    match errno {
        Some(libc::ENOENT) => Some(ControlStatus::Gone),
        Some(libc::EACCES | libc::EPERM) => Some(ControlStatus::Degraded),
        _ => None,
    }
}

pub(super) struct Monitored {
    swap: Metric<u64>,
    controls: Option<PressureControls>,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct EndUsage {
    pub(super) events: Option<MemoryEvents>,
    peak: Option<u64>,
    cpu: Option<u64>,
    pub(super) normal_exit: Option<bool>,
    pub(super) terminal_events: bool,
}

impl EndUsage {
    pub(super) fn read(platform: &dyn Platform, record: &OwnershipRecord) -> Self {
        let normal_exit = platform.exited_normally(record);
        let events = platform.memory_events(record);
        let usage = platform.usage(&record.agent).ok();
        Self {
            events,
            terminal_events: events.is_some(),
            peak: usage.as_ref().and_then(|usage| value(usage.memory_peak)),
            cpu: usage.as_ref().and_then(|usage| value(usage.cpu_usage_usec)),
            normal_exit,
        }
    }

    pub(super) fn or_earlier(mut self, earlier: Self) -> Self {
        if self.events.is_none() {
            self.events = earlier.events;
            self.terminal_events = earlier.events.is_some() && earlier.normal_exit.is_some();
        }
        self.normal_exit = self.normal_exit.or(earlier.normal_exit);
        self.peak = self.peak.max(earlier.peak);
        self.cpu = self.cpu.max(earlier.cpu);
        self
    }
}

fn value<T>(metric: Metric<T>) -> Option<T> {
    match metric {
        Metric::Value(value) => Some(value),
        Metric::Unavailable => None,
    }
}

pub(super) struct MonitorSample {
    usage: Option<CgroupUsage>,
    events: Option<MemoryEvents>,
    swap: Metric<u64>,
    controls: Option<Result<PressureControls>>,
    pane: Option<String>,
}

pub(super) enum Monitor {
    Verified(Box<MonitorSample>),
    Unverified {
        exited: bool,
        exit_code: Metric<i32>,
        end: EndUsage,
    },
    Cancelled,
}

impl Monitor {
    pub(super) fn read<B: Backend>(
        backend: &B,
        record: &OwnershipRecord,
        read_controls: bool,
        token: &AtomicBool,
    ) -> Self {
        let read = || -> Result<Self> {
            check_cancelled(token)?;
            if verify(backend, record).is_err() {
                check_cancelled(token)?;
                let before = EndUsage::read(backend.platform(), record);
                let exited = backend.exited(record).unwrap_or(false);
                check_cancelled(token)?;
                return Ok(Self::Unverified {
                    exited,
                    end: if exited {
                        EndUsage::read(backend.platform(), record).or_earlier(before)
                    } else {
                        EndUsage::default()
                    },
                    // Recovery sweep: exit_code consults the supervisor
                    // status file first (only when generation/boot_id/
                    // root identity match the DB record) and consumes it;
                    // missing/ignored files fall back to the v0.1 path.
                    exit_code: if exited {
                        backend.exit_code(record)
                    } else {
                        Metric::Unavailable
                    },
                });
            }
            let platform = backend.platform();
            check_cancelled(token)?;
            let controls = read_controls.then(|| {
                platform
                    .pressure_controls(&record.agent)
                    .map_err(Into::into)
            });
            check_cancelled(token)?;
            let usage = platform.usage(&record.agent).ok();
            let events = platform.memory_events(record);
            check_cancelled(token)?;
            let swap = backend.swap_room(record);
            check_cancelled(token)?;
            let pane = backend.capture_pane(record).ok();
            Ok(Self::Verified(Box::new(MonitorSample {
                usage,
                events,
                swap,
                controls,
                pane,
            })))
        };
        read().unwrap_or(Self::Cancelled)
    }
}

pub(super) struct PressureWork<'a, B> {
    pub(super) backend: &'a B,
    pub(super) record: &'a OwnershipRecord,
    pub(super) agent: &'a Agent,
    pub(super) memory_blocked: &'a AtomicBool,
    pub(super) token: &'a AtomicBool,
}

impl<B: Backend> PressureWork<'_, B> {
    pub(super) fn apply(self, actions: Vec<Action>) -> Vec<(Action, Result<()>)> {
        if check_cancelled(self.token).is_err() {
            return Vec::new();
        }
        let verified = verify(self.backend, self.record);
        let mut outcomes = Vec::with_capacity(actions.len());
        for action in actions {
            if check_cancelled(self.token).is_err() {
                break;
            }
            let result = match &verified {
                Ok(()) => self.enforce(&action).and_then(|()| self.read_back(&action)),
                Err(err) => Err(anyhow!("{err}")),
            };
            let lost = action.is_cgroup_control()
                && result
                    .as_ref()
                    .err()
                    .and_then(errno)
                    .and_then(|err| control_status(Some(err)))
                    .is_some();
            outcomes.push((action, result));
            if lost {
                break;
            }
        }
        outcomes
    }

    fn enforce(&self, action: &Action) -> Result<()> {
        check_cancelled(self.token)?;
        let platform = self.backend.platform();
        let limits = match action {
            Action::SetMemoryHigh { bytes, .. } => Limits {
                memory_high: Some(bytes.unwrap_or(self.agent.memory_max)),
                ..Limits::default()
            },
            Action::SetAgentCpuWeight(_, value) => Limits {
                cpu_weight: Some(self.agent.cpu_weight_under(*value).unwrap_or(100)),
                ..Limits::default()
            },
            Action::SetAgentCpuMax(_, value) => {
                let Some(limit) = self.agent.cpu_max_under(*value) else {
                    return self.backend.clear_cpu_max(self.record);
                };
                Limits {
                    cpu_max: Some(limit),
                    ..Limits::default()
                }
            }
            Action::SetAgentIoWeight(_, value) => {
                return self.backend.set_io_weight(self.record, *value)
            }
            Action::FreezeChildren(_) => {
                anyhow::ensure!(
                    !self.memory_blocked.load(Ordering::Acquire),
                    "memory pressure prevents freezing"
                );
                return platform
                    .freeze_children(self.record, true)
                    .map_err(Into::into);
            }
            Action::ThawChildren(_) => {
                return platform
                    .freeze_children(self.record, false)
                    .map_err(Into::into)
            }
            Action::Reclaim { bytes, .. } => {
                return platform
                    .reclaim(self.record, *bytes)
                    .map(|_| ())
                    .map_err(Into::into);
            }
            Action::StopIdleDevServer(_) => bail!("idle dev server control is unavailable"),
            _ => bail!("invalid per-agent pressure action"),
        };
        platform
            .set_limits(self.record, &limits)
            .map_err(Into::into)
    }

    fn read_back(&self, action: &Action) -> Result<()> {
        check_cancelled(self.token)?;
        if matches!(action, Action::Reclaim { .. }) {
            return Ok(());
        }
        let controls = self
            .backend
            .platform()
            .pressure_controls(&self.record.agent)?;
        anyhow::ensure!(
            controls_match(action, &controls, self.agent),
            "{} did not reach the requested value",
            action.name()
        );
        Ok(())
    }
}

fn controls_match(action: &Action, controls: &PressureControls, agent: &Agent) -> bool {
    match action {
        Action::SetMemoryHigh { bytes, .. } => {
            let page = controls.page_size.max(1);
            match (controls.memory_high, bytes) {
                (Metric::Value(Some(actual)), Some(bytes)) => actual == bytes / page * page,
                (Metric::Value(Some(actual)), None) => actual >= agent.memory_max / page * page,
                (Metric::Value(None), None) => true,
                _ => false,
            }
        }
        Action::FreezeChildren(_) => controls.children_frozen == Metric::Value((true, true)),
        Action::ThawChildren(_) => controls.children_frozen == Metric::Value((false, false)),
        Action::SetAgentCpuWeight(_, value) => {
            controls.cpu_weight == Metric::Value(agent.cpu_weight_under(*value).unwrap_or(100))
        }
        Action::SetAgentCpuMax(_, value) => {
            controls.cpu_max == Metric::Value(agent.cpu_max_under(*value))
        }
        Action::SetAgentIoWeight(_, value) => {
            controls.io_weight == Metric::Value(value.unwrap_or(100))
        }
        _ => false,
    }
}

/// Build an admission sample from platform reads (F5 fail-closed:
/// an unreadable required domain yields a
/// `domain_metrics_unavailable` sample). Used on the scheduler
/// thread and in Lifecycle workers (B5); callers inject PSI.
pub(super) fn build_admission_sample(platform: &dyn vivarium_core::Platform) -> AdmissionSample {
    let Ok(host) = platform.host_memory() else {
        return AdmissionSample::UNAVAILABLE;
    };
    match platform.admission_cgroup_limits() {
        Ok(limits) => AdmissionSample::from_cgroup(host, Ok(limits)),
        Err(error) => {
            let unknown = vivarium_core::admission::AdmissionDomainSnapshot {
                domain: "/".to_owned(),
                control: vivarium_core::admission::MemoryControl::Max,
                limit_bytes: None,
                current_bytes: Metric::Unavailable,
                a_bytes: Metric::Unavailable,
            };
            let mut sample = AdmissionSample::from_domains(host, Ok(vec![unknown]));
            sample.cgroup_fallback_reason = Some(format!("domain_metrics_unavailable: {error}"));
            sample
        }
    }
}

impl<B: Backend> Engine<B> {
    #[cfg(test)]
    pub(super) fn tick(&mut self) -> Result<()> {
        self.tick_at(self.start.elapsed())
    }

    pub(super) fn tick_at(&mut self, now: Duration) -> Result<()> {
        self.reload_pending_history(now);
        vivarium_sys::reap_deferred_commands();
        self.reconcile_execs();
        self.reconcile_spawns();
        self.reconcile_spawns();
        self.reconcile_orphaned_starts();
        self.retry_pending_restore(now);
        self.update_gate_tracking();
        let host = self.backend.platform().host_memory().ok();
        let memory_psi = self.psi(PsiResource::Memory);
        let candidates: Vec<_> = self
            .agents
            .iter()
            .filter_map(|(id, agent)| {
                let observed = self.monitored.get(id)?;
                if agent.stop_intent.is_some()
                    || self.control_status.get(id) == Some(&ControlStatus::Gone)
                {
                    return None;
                }
                Some(AgentPressure {
                    id: id.clone(),
                    priority: agent.priority,
                    state: agent.state,
                    memory_current: self
                        .metrics
                        .get(id)
                        .filter(|m| m.at.elapsed() <= SAMPLE_INTERVAL * 2)
                        .map_or(Metric::Unavailable, |m| {
                            Metric::Value(
                                m.sample
                                    .memory_current
                                    .saturating_add(self.controlled_build_memory(id)),
                            )
                        }),
                    swap_room_bytes: observed.swap,
                    // The platform does not yet discover owned idle development servers.
                    has_idle_dev_server: false,
                })
            })
            .collect();
        if let Some(memory) = host {
            self.plan_pressure(now, memory, memory_psi, &candidates);
        } else {
            self.pressure_label = Some("unavailable".into());
            self.memory_critical = false;
        }

        let mut active: Vec<_> = self
            .agents
            .values()
            .filter(|agent| {
                agent.ownership.is_some()
                    && (agent.state != AgentState::Starting || agent.stop_intent.is_some())
                    && !self.flights.contains_key(&agent.id)
            })
            .cloned()
            .collect();
        if let Some(cursor) = &self.monitor_cursor {
            let after_cursor = active.partition_point(|agent| agent.id <= *cursor);
            active.rotate_left(after_cursor);
        }
        for agent in active {
            if agent.stop_intent.is_some() {
                self.retry_stop(agent, now)?;
            } else {
                let id = agent.id.clone();
                match self.start_monitor(agent) {
                    Ok(()) => self.monitor_cursor = Some(id),
                    Err(err) => skip_busy(err)?,
                }
            }
        }

        if let Some(_host) = host.filter(|_| self.admission.has_queued()) {
            self.refresh_agent_admission_usage();
            let mut sample = build_admission_sample(self.backend.platform());
            sample.memory_psi = memory_psi;
            while self.workers.lifecycle_available() {
                let Some(decision) = self
                    .admission
                    .retry_next_eligible(sample.clone(), |id| !self.flights.contains_key(id))
                else {
                    break;
                };
                // E2-R3: DaemonSpawn queue entries share this decide
                // order. A pending spawn has no Agent row: when the
                // head is a spawn, promotion happens in
                // reconcile_spawns (recheck) — never apply_admission.
                let is_pending_spawn = self
                    .spawns
                    .values()
                    .any(|worker| worker.pending.is_some() && worker.agent == decision.id);
                if is_pending_spawn {
                    self.record_admission(
                        "admission",
                        Some(&decision.id),
                        decision.reason.as_str(),
                        &decision.memory,
                    );
                    break;
                }
                // D4: exec queue entries also have no Agent row.
                // decide() may already have consumed the ticket and
                // counted the reserve in the ledger; promotion is
                // the client's replay claim, never apply_admission.
                // Record and break like spawns instead of failing
                // the whole tick on `get` (which also skipped the
                // capacity-diagnostics refresh below).
                let is_exec_ticket = !self.agents.contains_key(&decision.id)
                    && self
                        .store
                        .reservation(&format!("exec-{}", decision.id.0))
                        .ok()
                        .flatten()
                        .is_some();
                if is_exec_ticket {
                    self.record_admission(
                        "admission",
                        Some(&decision.id),
                        decision.reason.as_str(),
                        &decision.memory,
                    );
                    break;
                }
                if !decision.admitted() {
                    let agent = self.get(&decision.id)?;
                    if (decision.reason == Reason::ReservationExceedsCapacity
                        || agent.capacity_reason)
                        && self.update_queue_reason(agent, decision.reason, &decision.memory)?
                    {
                        self.record_admission(
                            "admission",
                            Some(&decision.id),
                            decision.reason.as_str(),
                            &decision.memory,
                        );
                    }
                    break;
                }
                self.record_admission(
                    "admission",
                    Some(&decision.id),
                    decision.reason.as_str(),
                    &decision.memory,
                );
                self.apply_admission(decision)?;
            }
            self.refresh_capacity_diagnostics(&sample)?;
        }
        Ok(())
    }

    fn plan_pressure(
        &mut self,
        now: Duration,
        memory: HostMemory,
        memory_psi: Metric<Psi>,
        candidates: &[AgentPressure],
    ) {
        let plan = self.pressure.tick(
            PressureSample {
                now,
                memory,
                memory_psi,
                cpu_psi: self.psi(PsiResource::Cpu),
                io_psi: self.psi(PsiResource::Io),
            },
            &self.caps,
            candidates,
        );
        self.memory_critical = plan.levels.memory == Level::Critical;
        if matches!(
            plan.memory_stage,
            MemoryStage::Green | MemoryStage::Blocking
        ) {
            self.checkpoint_holds.retain(|id| {
                self.flights
                    .get(id)
                    .is_some_and(|flight| flight.kind == Work::Evict)
            });
        }
        self.pressure_label = pressure_label(plan.levels);
        let mut targets: BTreeMap<AgentId, Vec<Action>> = BTreeMap::new();
        for action in plan.actions {
            match action {
                Action::SetAdmissionBlocked(blocked) => {
                    self.admission.set_blocked(blocked);
                    self.memory_blocked.store(blocked, Ordering::Release);
                }
                Action::SetGateTokenLimit(limit) => self.gate.set_token_limit(limit),
                Action::SetCpuWeight(value) => self.cpu_weight = value,
                Action::SetCpuMax(value) => self.cpu_max = value,
                Action::SetIoWeight(value) => self.io_weight = value,
                _ => {
                    if let Some(id) = action.agent() {
                        targets.entry(id.clone()).or_default().push(action);
                    }
                }
            }
        }

        for candidate in candidates {
            let id = &candidate.id;
            if self.flights.contains_key(id) {
                continue;
            }
            let controls = self
                .monitored
                .get_mut(id)
                .and_then(|observed| observed.controls.take());
            if let Some(controls) = controls {
                self.reconcile_controls(id, &controls, &mut targets);
            }
        }

        let mut eviction_active = self
            .flights
            .values()
            .any(|flight| flight.kind == Work::Evict)
            || self.agents.values().any(|agent| {
                agent
                    .stop_intent
                    .as_ref()
                    .is_some_and(|intent| intent.state == AgentState::Evicted)
            });
        for (id, mut actions) in targets {
            if self.checkpoint_holds.contains(&id) {
                actions.retain(|action| {
                    !matches!(
                        action,
                        Action::ThawChildren(_) | Action::SetMemoryHigh { bytes: None, .. }
                    )
                });
            }
            if eviction_active {
                actions.retain(|action| !matches!(action, Action::Evict(_)));
            }
            if actions.is_empty() {
                continue;
            }
            if self.flights.contains_key(&id) {
                // An earlier sample or enforcement is still in flight. Keep
                // transient work pending and retry against the next policy sample.
                for action in actions {
                    self.pressure.defer(action, now);
                }
            } else if let Some(evict) = actions
                .iter()
                .find(|action| matches!(action, Action::Evict(_)))
            {
                match self.start_eviction(&id) {
                    Ok(()) => eviction_active = true,
                    Err(err) if err.is::<Busy>() => self.pressure.defer(evict.clone(), now),
                    Err(err) => self.pressure_outcome(evict.clone(), Err(err)),
                }
            } else if let Err(err) = self.start_pressure(&id, actions.clone()) {
                for action in actions {
                    if err.is::<Busy>() {
                        self.pressure.defer(action, now);
                    } else {
                        self.pressure_outcome(action, Err(anyhow!("{err}")));
                    }
                }
            }
        }
    }

    pub(super) fn apply_monitor(&mut self, mut agent: Agent, monitor: Monitor) -> Result<()> {
        match monitor {
            Monitor::Verified(sample) => {
                let MonitorSample {
                    usage,
                    events,
                    swap,
                    controls,
                    pane,
                } = *sample;
                self.record_usage(&agent.id, usage, events);
                let reason = if agent.state == AgentState::Starting
                    || agent.state.treatment().requires_admission
                    || agent.reason.as_deref() == Some("launch_failed")
                {
                    Some("launch_recovered")
                } else if agent.state == AgentState::Error {
                    Some("ownership_reverified")
                } else if agent.state == AgentState::Gated
                    && !self.tickets.values().any(|ticket| {
                        ticket.agent.as_ref() == Some(&agent.id) && ticket.position.is_some()
                    })
                {
                    Some("daemon_recovered")
                } else {
                    None
                };
                if let Some(reason) = reason {
                    let (state, reason) = agent.verified_state(reason);
                    // Legacy admission states cannot transition directly to Throttled.
                    let state = if agent.state.can_transition_to(state) {
                        state
                    } else {
                        AgentState::Running
                    };
                    self.change(agent.clone(), state, reason, None)?;
                    agent.state = state;
                }
                self.detect(&mut agent, pane)?;
                let controls = match controls {
                    Some(Ok(controls)) => Some(controls),
                    Some(Err(err)) => {
                        self.pressure_failure(&agent.id, "read_pressure_controls", &err, true);
                        None
                    }
                    None => None,
                };
                self.monitored
                    .insert(agent.id, Monitored { swap, controls });
            }
            Monitor::Unverified {
                exited,
                exit_code,
                end,
            } => self.observe_unverified(agent, exited, exit_code, end)?,
            Monitor::Cancelled => {}
        }
        Ok(())
    }

    pub(super) fn admission_memory(&mut self) -> AdmissionSample {
        self.refresh_admission_usage();
        self.sample_admission_memory()
    }

    pub(super) fn refresh_admission_usage(&mut self) {
        self.sample_builds();
        self.refresh_agent_admission_usage();
    }

    pub(super) fn sample_admission_memory(&mut self) -> AdmissionSample {
        let mut sample = build_admission_sample(self.backend.platform());
        sample.memory_psi = if self.admission.uses_memory_psi() {
            self.psi(PsiResource::Memory)
        } else {
            Metric::Unavailable
        };
        if let Some(reason) = sample
            .cgroup_fallback_reason
            .as_deref()
            .filter(|_| !self.logged_cgroup_fallback)
        {
            let _ = writeln!(
                std::io::stderr(),
                "vivarium: admission domain metrics unavailable; refusing new admissions: {reason}"
            );
            self.logged_cgroup_fallback = true;
        }
        sample
    }

    // Retry only considers the head and any eligible backfill. Check the
    // absolute capacity of every ticket, including when launch workers are busy.
    fn refresh_capacity_diagnostics(&mut self, sample: &AdmissionSample) -> Result<()> {
        if !self.admission.has_queued() {
            return Ok(());
        }
        let mut memory = self.admission.check_memory(sample, None);
        let changes: Vec<_> = self
            .admission
            .queued_reservations()
            .filter_map(|(id, bytes)| {
                let agent = self.agents.get(id)?;
                let reason = if memory.exceeds_capacity(bytes) {
                    Reason::ReservationExceedsCapacity
                } else if agent.capacity_reason {
                    Reason::QueueOrder
                } else {
                    return None;
                };
                Some((agent.clone(), bytes, reason))
            })
            .collect();
        for (agent, bytes, reason) in changes {
            memory.r_new_bytes = bytes;
            let id = agent.id.clone();
            if self.update_queue_reason(agent, reason, &memory)? {
                self.record_admission("admission", Some(&id), reason.as_str(), &memory);
            }
        }
        Ok(())
    }

    fn refresh_agent_admission_usage(&mut self) {
        for agent in self.agents.values() {
            if agent.state == AgentState::Starting {
                continue;
            }
            let Some(record) = &agent.ownership else {
                continue;
            };
            let usage = self.backend.admission_usage(record);
            self.admission.update_usage(&agent.id, usage);
        }
    }

    pub(super) fn psi(&self, resource: PsiResource) -> Metric<Psi> {
        self.backend
            .platform()
            .host_psi(resource)
            .unwrap_or(Metric::Unavailable)
    }

    fn record_usage(
        &mut self,
        id: &AgentId,
        sample: Option<CgroupUsage>,
        events: Option<MemoryEvents>,
    ) {
        let Some(sample) = sample else {
            self.admission.update_usage(id, Metric::Unavailable);
            // Keep the previous counters for recording a completed session.
            return;
        };
        let at = Instant::now();
        let cpu_percent = self
            .metrics
            .get(id)
            .map_or(Metric::Unavailable, |previous| {
                match (previous.sample.cpu_usage_usec, sample.cpu_usage_usec) {
                    (Metric::Value(base), Metric::Value(now)) if now >= base => {
                        let elapsed = at.saturating_duration_since(previous.at).as_secs_f64();
                        if elapsed > 0.0 {
                            Metric::Value((now - base) as f64 / (10_000.0 * elapsed))
                        } else {
                            Metric::Unavailable
                        }
                    }
                    _ => Metric::Unavailable,
                }
            });
        let memory = Metric::Value(sample.memory_current);
        self.admission.update_usage(id, memory);
        self.metrics.insert(
            id.clone(),
            LiveMetrics {
                sample,
                at,
                cpu_percent,
                events,
            },
        );
    }

    pub(super) fn finished_sample(
        &mut self,
        agent: &Agent,
        end: EndUsage,
        normal_exit: bool,
        evicted: bool,
    ) -> Option<FinishedSample> {
        let latest = self.metrics.get(&agent.id);
        let peak = end
            .peak
            .max(latest.and_then(|m| value(m.sample.memory_peak)));
        let cpu = end
            .cpu
            .max(latest.and_then(|m| value(m.sample.cpu_usage_usec)));
        let Some(launch) = &agent.launch else {
            // The old running row has no command receipt or event baseline.
            if let (Some(peak_bytes), Some(cpu_usec)) = (peak, cpu) {
                if let Err(err) = self.save_legacy_history(
                    agent,
                    Sample {
                        peak_bytes,
                        cpu_usec,
                        memory_source: UsageSource::Cgroup,
                        cpu_source: UsageSource::Cgroup,
                    },
                ) {
                    eprintln!("vivarium: cannot retain agent history: {err}");
                }
            }
            return None;
        };
        let observed_events = end.events.or(latest.and_then(|m| m.events));
        let limit = observed_events
            .or(launch.start_events)
            .and_then(|e| e.memory_max);
        let scoped = launch.scoped;
        Some(FinishedSample {
            outcome: SampleOutcome::classify(
                scoped,
                evicted,
                normal_exit && end.terminal_events,
                launch.start_events,
                observed_events,
                peak,
            ),
            peak,
            cpu,
            limit,
            finished_at: chrono::Utc::now().timestamp(),
        })
    }

    pub(super) fn commit_pressure(
        &mut self,
        mut agent: Agent,
        outcomes: Vec<(Action, Result<()>)>,
    ) {
        for (action, result) in outcomes {
            let result = result.and_then(|()| {
                let mut updated = agent.clone();
                match &action {
                    Action::SetMemoryHigh { bytes, .. } => {
                        updated.throttle.memory_high = bytes.is_some()
                    }
                    Action::FreezeChildren(_) => updated.throttle.cpu_freeze = true,
                    Action::ThawChildren(_) => updated.throttle.cpu_freeze = false,
                    _ => return Ok(()),
                }
                self.mark_throttle(updated.clone())?;
                agent = self.get(&updated.id)?;
                Ok(())
            });
            self.pressure_outcome(action, result);
        }
    }

    pub(super) fn pressure_outcome(&mut self, action: Action, result: Result<()>) {
        if let (Some(id), Err(err)) = (action.agent(), &result) {
            self.pressure_failure(id, action.name(), err, action.is_cgroup_control());
        }
        self.pressure
            .record_outcome(action, result.is_ok(), self.start.elapsed());
    }

    pub(super) fn forget_controls(&mut self, id: &AgentId) {
        self.monitored.remove(id);
        self.control_status.remove(id);
        self.enforcement_events.retain(|key, _| &key.agent != id);
        self.pressure.forget_agent(id);
    }

    fn pressure_failure(
        &mut self,
        agent: &AgentId,
        action: &'static str,
        err: &anyhow::Error,
        cgroup: bool,
    ) {
        let errno = errno(err);
        let status = if cgroup { control_status(errno) } else { None };
        if let Some(status) = status {
            self.control_status.insert(agent.clone(), status);
            self.pressure.suspend_controls(agent);
        }
        let key = FailureKey {
            agent: agent.clone(),
            errno,
            action: errno.is_none().then_some(action),
        };
        let saved = if let Some((seq, count)) = self.enforcement_events.get_mut(&key) {
            let next = count.saturating_add(1);
            self.store
                .update_event_count(*seq, next)
                .map(|()| *count = next)
        } else {
            let suffix = match status {
                Some(ControlStatus::Gone) => " (cgroup gone)",
                Some(ControlStatus::Degraded) => " (delegated control degraded)",
                None => "",
            };
            let event = Event {
                ts: timestamp(),
                agent: Some(agent.clone()),
                kind: "enforcement_failed".into(),
                reason: Some(format!("{action}: {err}{suffix}")),
                from: None,
                to: None,
                mem_mb: None,
                snapshot: None,
                count: Some(1),
                errno,
                admission_memory: None,
                admission_total: None,
                admission_fallback_reason: None,
                diagnostic: None,
            };
            self.store.event(&event).map(|seq| {
                self.enforcement_events.insert(key, (seq, 1));
            })
        };
        if saved.is_err() {
            eprintln!("vivarium: cannot record pressure enforcement failure");
        }
    }

    fn reconcile_controls(
        &self,
        id: &AgentId,
        controls: &PressureControls,
        targets: &mut BTreeMap<AgentId, Vec<Action>>,
    ) {
        let Some(agent) = self.agents.get(id) else {
            return;
        };
        let bytes = self.pressure.memory_high(id);
        let freeze = self.pressure.children_frozen(id);
        let mut reconcile = |state_matches: bool, action: Action| {
            if (!state_matches || !controls_match(&action, controls, agent))
                && self.pressure.can_apply(&action)
                && !self.pressure.retry_pending(&action)
            {
                let actions = targets.entry(id.clone()).or_default();
                if !actions.contains(&action) {
                    actions.push(action);
                }
            }
        };
        if matches!(controls.memory_high, Metric::Value(_)) {
            reconcile(
                agent.throttle.memory_high == bytes.is_some(),
                Action::SetMemoryHigh {
                    agent: id.clone(),
                    bytes,
                },
            );
        }
        if matches!(controls.children_frozen, Metric::Value(_)) {
            reconcile(
                agent.throttle.cpu_freeze == freeze,
                if freeze {
                    Action::FreezeChildren(id.clone())
                } else {
                    Action::ThawChildren(id.clone())
                },
            );
        }
        if agent.priority == Priority::Background {
            if matches!(controls.cpu_weight, Metric::Value(_)) {
                reconcile(true, Action::SetAgentCpuWeight(id.clone(), self.cpu_weight));
            }
            if matches!(controls.cpu_max, Metric::Value(_)) {
                reconcile(true, Action::SetAgentCpuMax(id.clone(), self.cpu_max));
            }
            if matches!(controls.io_weight, Metric::Value(_)) {
                reconcile(true, Action::SetAgentIoWeight(id.clone(), self.io_weight));
            }
        }
    }

    fn mark_throttle(&mut self, entry: Agent) -> Result<()> {
        if let Some(reason) = entry.throttle.reason() {
            self.change(entry, AgentState::Throttled, reason, None)?;
        } else if entry.state == AgentState::Throttled {
            let gated = self
                .tickets
                .values()
                .any(|t| t.agent.as_ref() == Some(&entry.id) && t.position.is_some());
            let target = if gated {
                AgentState::Gated
            } else {
                AgentState::Running
            };
            self.change(entry, target, "pressure_relieved", None)?;
        } else {
            self.put(entry, None)?;
        }
        Ok(())
    }
}

fn pressure_label(levels: PressureLevels) -> Option<String> {
    let mut types = Vec::new();
    if levels.memory > Level::Green {
        types.push("memory");
    }
    for (name, level) in [
        ("cpu", levels.cpu),
        ("io", levels.io),
        ("swap", levels.swap),
    ] {
        if matches!(level, Metric::Value(level) if level > Level::Green) {
            types.push(name);
        }
    }
    (!types.is_empty()).then(|| types.join(","))
}
