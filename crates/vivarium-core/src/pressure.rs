//! Deterministic pressure policy. The daemon supplies monotonic samples and
//! ownership-verified candidates, then applies the resulting actions in order.

use crate::{
    admission::scale_bytes,
    config::{Config, CpuPressureConfig, MemoryPressureConfig},
    eviction::{can_freeze_children, pick_victim, Candidate},
    AgentId, AgentState, Capabilities, HostMemory, Metric, Priority, Psi, MIB,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

// Unconfigured v0.1 policy thresholds. PSI values are avg10 percentages.
const IO_SOME: f64 = 10.0;
const IO_FULL: f64 = 5.0;
const SWAP_BYTES_PER_SECOND: u64 = 16 * MIB;
const SWAP_ESCALATE_AFTER: Duration = Duration::from_secs(5);
const EVICTION_INTERVAL: Duration = Duration::from_secs(1);
const RETRY_INTERVAL: Duration = Duration::from_secs(1);
const MAX_MEMORY_HIGH_FAILURES: u8 = 3;
const MAX_RETRY_INTERVAL: Duration = Duration::from_secs(8);
const MAX_RECLAIM_BYTES: u64 = 64 * MIB;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Green,
    Elevated,
    High,
    Critical,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PressureLevels {
    pub memory: Level,
    pub cpu: Metric<Level>,
    pub io: Metric<Level>,
    pub swap: Metric<Level>,
}

impl Default for PressureLevels {
    fn default() -> Self {
        Self {
            memory: Level::Green,
            cpu: Metric::Unavailable,
            io: Metric::Unavailable,
            swap: Metric::Unavailable,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryStage {
    Green,
    Blocking,
    Throttling,
    StoppingIdleServers,
    Evicting,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PressureSample {
    pub now: Duration,
    pub memory: HostMemory,
    pub memory_psi: Metric<Psi>,
    pub cpu_psi: Metric<Psi>,
    pub io_psi: Metric<Psi>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AgentPressure {
    pub id: AgentId,
    pub priority: Priority,
    pub state: AgentState,
    pub memory_current: Metric<u64>,
    /// Effective remaining swap capacity for this cgroup, including its limit.
    /// Zero for swap.max=0; Unavailable if room cannot be established.
    pub swap_room_bytes: Metric<u64>,
    pub has_idle_dev_server: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Action {
    /// The shared admission ledger blocks both launches and gate grants.
    SetAdmissionBlocked(bool),
    SetGateTokenLimit(usize),
    SetMemoryHigh {
        agent: AgentId,
        bytes: Option<u64>,
    },
    Reclaim {
        agent: AgentId,
        bytes: u64,
    },
    StopIdleDevServer(AgentId),
    /// Snapshot first, stop the owned tree, then requeue using Admission::evict.
    Evict(AgentId),
    /// CPU and I/O settings target live background agents. None restores baseline.
    SetCpuWeight(Option<u32>),
    SetCpuMax(Option<(u64, u64)>),
    FreezeChildren(AgentId),
    ThawChildren(AgentId),
    SetIoWeight(Option<u32>),
    SetAgentCpuWeight(AgentId, Option<u32>),
    SetAgentCpuMax(AgentId, Option<(u64, u64)>),
    SetAgentIoWeight(AgentId, Option<u32>),
}

impl Action {
    pub fn agent(&self) -> Option<&AgentId> {
        match self {
            Self::SetMemoryHigh { agent, .. }
            | Self::Reclaim { agent, .. }
            | Self::StopIdleDevServer(agent)
            | Self::Evict(agent)
            | Self::FreezeChildren(agent)
            | Self::ThawChildren(agent)
            | Self::SetAgentCpuWeight(agent, _)
            | Self::SetAgentCpuMax(agent, _)
            | Self::SetAgentIoWeight(agent, _) => Some(agent),
            _ => None,
        }
    }

    pub fn is_cgroup_control(&self) -> bool {
        matches!(
            self,
            Self::SetMemoryHigh { .. }
                | Self::Reclaim { .. }
                | Self::FreezeChildren(_)
                | Self::ThawChildren(_)
                | Self::SetAgentCpuWeight(..)
                | Self::SetAgentCpuMax(..)
                | Self::SetAgentIoWeight(..)
        )
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::SetAdmissionBlocked(_) => "set_admission_blocked",
            Self::SetGateTokenLimit(_) => "set_gate_token_limit",
            Self::SetMemoryHigh { .. } => "set_memory_high",
            Self::Reclaim { .. } => "reclaim_memory",
            Self::StopIdleDevServer(_) => "stop_idle_dev_server",
            Self::Evict(_) => "evict",
            Self::SetCpuWeight(_) | Self::SetAgentCpuWeight(..) => "set_cpu_weight",
            Self::SetCpuMax(_) | Self::SetAgentCpuMax(..) => "set_cpu_max",
            Self::FreezeChildren(_) => "freeze_children",
            Self::ThawChildren(_) => "thaw_children",
            Self::SetIoWeight(_) | Self::SetAgentIoWeight(..) => "set_io_weight",
        }
    }
}

#[derive(Debug)]
struct Retry {
    next: Duration,
    delay: Duration,
    failures: u8,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PressurePlan {
    pub levels: PressureLevels,
    pub memory_stage: MemoryStage,
    pub actions: Vec<Action>,
}

#[derive(Debug)]
pub struct PressureController {
    memory_config: MemoryPressureConfig,
    cpu_config: CpuPressureConfig,
    headroom: f64,
    base_tokens: usize,
    levels: PressureLevels,
    last_sample: Option<PressureSample>,
    swap_growing_since: Option<Duration>,
    memory_stage: MemoryStage,
    memory_stage_since: Duration,
    admission_blocked: bool,
    memory_throttled: BTreeMap<AgentId, u64>,
    pending: BTreeMap<Action, Retry>,
    uncontrolled: BTreeSet<AgentId>,
    failed_memory_high: BTreeSet<AgentId>,
    last_eviction: Option<Duration>,
    cpu_level: Level,
    cpu_cool_since: Option<Duration>,
    frozen: BTreeSet<AgentId>,
    io_restricted: bool,
}

impl PressureController {
    pub fn new(config: &Config, cores: usize) -> Self {
        Self {
            memory_config: config.pressure.memory,
            cpu_config: config.pressure.cpu,
            headroom: config.admission.headroom,
            base_tokens: config.gate.build.tokens.resolve(cores),
            levels: PressureLevels::default(),
            last_sample: None,
            swap_growing_since: None,
            memory_stage: MemoryStage::Green,
            memory_stage_since: Duration::ZERO,
            admission_blocked: false,
            memory_throttled: BTreeMap::new(),
            pending: BTreeMap::new(),
            uncontrolled: BTreeSet::new(),
            failed_memory_high: BTreeSet::new(),
            last_eviction: None,
            cpu_level: Level::Green,
            cpu_cool_since: None,
            frozen: BTreeSet::new(),
            io_restricted: false,
        }
    }

    /// One input sample per tick. Duplicate and out-of-order samples do not
    /// advance the policy, repeat one-shot actions, or reset recovery timers.
    /// Apply actions to verified targets and report each outcome through
    /// [Self::record_outcome]. Snapshotting and process I/O live in the daemon.
    pub fn tick(
        &mut self,
        sample: PressureSample,
        caps: &Capabilities,
        agents: &[AgentPressure],
    ) -> PressurePlan {
        let mut actions = Vec::new();
        if !self.last_sample.is_some_and(|last| sample.now <= last.now) {
            let swap = self.swap_level(sample);
            self.levels = PressureLevels {
                memory: memory_level(
                    sample.memory,
                    sample.memory_psi,
                    self.headroom,
                    self.memory_config,
                ),
                cpu: classify_cpu(sample.cpu_psi, self.cpu_config.psi_some_avg10),
                io: classify_io(sample.io_psi),
                swap,
            };
            self.last_sample = Some(sample);
            self.frozen.retain(|id| is_live(id, agents));
            self.handle_memory(sample, caps, agents, &mut actions);
            self.handle_cpu(sample.now, caps, agents, &mut actions);
            self.handle_io(caps, &mut actions);
            let mut pending = std::mem::take(&mut self.pending);
            pending.retain(|action, _| self.still_desired(action, agents));
            actions.retain(|action| self.can_apply(action) && !pending.contains_key(action));
            for (action, retry) in &pending {
                if retry.next <= sample.now {
                    actions.push(action.clone());
                }
            }
            self.pending = pending;
            // Thaw retries also precede new eviction attempts.
            actions.sort_by_key(|action| matches!(action, Action::Evict(_)));
        }
        PressurePlan {
            levels: self.levels,
            memory_stage: self.memory_stage,
            actions,
        }
    }

    pub fn memory_high(&self, agent: &AgentId) -> Option<u64> {
        self.memory_throttled.get(agent).copied()
    }

    pub fn children_frozen(&self, agent: &AgentId) -> bool {
        self.frozen.contains(agent)
    }

    pub fn retry_pending(&self, action: &Action) -> bool {
        self.pending.contains_key(action)
    }

    pub fn can_apply(&self, action: &Action) -> bool {
        if let Some(id) = action.agent() {
            if action.is_cgroup_control() && self.uncontrolled.contains(id) {
                return false;
            }
            if matches!(
                action,
                Action::SetMemoryHigh { bytes: Some(_), .. } | Action::Reclaim { .. }
            ) && self.failed_memory_high.contains(id)
            {
                return false;
            }
        }
        true
    }

    /// The cgroup vanished or delegated control was lost for this run.
    pub fn suspend_controls(&mut self, agent: &AgentId) {
        self.uncontrolled.insert(agent.clone());
        if self.memory_throttled.contains_key(agent) {
            self.failed_memory_high.insert(agent.clone());
        }
        self.pending
            .retain(|action, _| action.agent() != Some(agent) || !action.is_cgroup_control());
        self.frozen.remove(agent);
    }

    pub fn forget_agent(&mut self, agent: &AgentId) {
        self.uncontrolled.remove(agent);
        self.failed_memory_high.remove(agent);
        self.memory_throttled.remove(agent);
        self.frozen.remove(agent);
        self.pending
            .retain(|action, _| action.agent() != Some(agent));
    }

    /// An agent can have at most one in-flight operation. A scheduling delay
    /// does not count as an enforcement failure.
    pub fn defer(&mut self, action: Action, now: Duration) {
        self.pending.entry(action).or_insert(Retry {
            next: now.saturating_add(RETRY_INTERVAL),
            delay: Duration::ZERO,
            failures: 0,
        });
    }

    pub fn record_outcome(&mut self, action: Action, success: bool, now: Duration) {
        if success || !self.can_apply(&action) {
            self.pending.remove(&action);
            return;
        }
        let previous = self.pending.get(&action);
        let failures = previous.map_or(1, |retry| retry.failures.saturating_add(1));
        if let Action::SetMemoryHigh {
            agent,
            bytes: Some(_),
        } = &action
        {
            if failures >= MAX_MEMORY_HIGH_FAILURES {
                self.failed_memory_high.insert(agent.clone());
                self.pending.remove(&action);
                return;
            }
        }
        let delay = previous.map_or(RETRY_INTERVAL, |retry| {
            (retry.delay * 2).clamp(RETRY_INTERVAL, MAX_RETRY_INTERVAL)
        });
        self.pending.insert(
            action,
            Retry {
                next: now.saturating_add(delay),
                delay,
                failures,
            },
        );
    }

    fn still_desired(&self, action: &Action, agents: &[AgentPressure]) -> bool {
        if !self.can_apply(action) || action.agent().is_some_and(|id| !is_live(id, agents)) {
            return false;
        }
        match action {
            Action::SetAdmissionBlocked(value) => *value == self.admission_blocked,
            Action::SetGateTokenLimit(limit) => {
                *limit
                    == if self.io_restricted {
                        self.base_tokens / 2
                    } else {
                        self.base_tokens
                    }
            }
            Action::SetMemoryHigh { agent, bytes } => *bytes == self.memory_high(agent),
            Action::FreezeChildren(agent) => !self.admission_blocked && self.children_frozen(agent),
            Action::ThawChildren(agent) => !self.children_frozen(agent),
            Action::Reclaim { agent, bytes } => self.memory_stage == MemoryStage::Throttling
                && self.memory_high(agent).is_some()
                && self.levels.swap == Metric::Value(Level::Green)
                && agents.iter().any(|entry| {
                    entry.id == *agent
                        && matches!(entry.swap_room_bytes, Metric::Value(room) if room >= *bytes)
                }),
            Action::Evict(_) => self.memory_stage == MemoryStage::Evicting,
            Action::StopIdleDevServer(agent) => {
                self.memory_stage == MemoryStage::StoppingIdleServers
                    && agents
                        .iter()
                        .any(|entry| entry.id == *agent && entry.has_idle_dev_server)
            }
            Action::SetCpuWeight(value) | Action::SetAgentCpuWeight(_, value) => {
                *value == (self.cpu_level >= Level::Elevated).then_some(50)
            }
            Action::SetCpuMax(value) | Action::SetAgentCpuMax(_, value) => {
                *value == (self.cpu_level >= Level::High).then_some((50_000, 100_000))
            }
            Action::SetIoWeight(value) | Action::SetAgentIoWeight(_, value) => {
                *value == self.io_restricted.then_some(50)
            }
        }
    }

    fn swap_level(&mut self, sample: PressureSample) -> Metric<Level> {
        let Some(last) = self
            .last_sample
            .filter(|last| last.memory.swap_total == sample.memory.swap_total)
        else {
            self.swap_growing_since = None;
            return Metric::Unavailable;
        };
        let added_bytes = sample
            .memory
            .swap_total
            .min(last.memory.swap_free)
            .saturating_sub(sample.memory.swap_free);
        let elapsed = sample.now - last.now;
        let growing = u128::from(added_bytes) * 1_000_000_000
            >= u128::from(SWAP_BYTES_PER_SECOND) * elapsed.as_nanos();
        if !growing {
            self.swap_growing_since = None;
            return Metric::Value(Level::Green);
        }
        let since = self.swap_growing_since.get_or_insert(sample.now);
        let level = if sample.now - *since >= SWAP_ESCALATE_AFTER {
            Level::High
        } else {
            Level::Elevated
        };
        Metric::Value(level)
    }

    fn handle_memory(
        &mut self,
        sample: PressureSample,
        caps: &Capabilities,
        agents: &[AgentPressure],
        actions: &mut Vec<Action>,
    ) {
        let swap_pressure = matches!(
            self.levels.swap,
            Metric::Value(Level::Elevated | Level::High)
        );
        let memory_response =
            self.levels.memory != Level::Green || self.levels.swap == Metric::Value(Level::High);
        let blocked = memory_response || swap_pressure;
        if blocked != self.admission_blocked {
            actions.push(Action::SetAdmissionBlocked(blocked));
            self.admission_blocked = blocked;
        }
        if blocked {
            // Memory pressure never freezes children.
            self.thaw_children(actions);
        }
        self.memory_throttled.retain(|id, _| is_live(id, agents));
        if !memory_response {
            self.failed_memory_high.clear();
            for (agent, _) in std::mem::take(&mut self.memory_throttled) {
                actions.push(Action::SetMemoryHigh { agent, bytes: None });
            }
            self.memory_stage = if blocked {
                MemoryStage::Blocking
            } else {
                MemoryStage::Green
            };
            self.last_eviction = None;
            return;
        }

        let entering = matches!(
            self.memory_stage,
            MemoryStage::Green | MemoryStage::Blocking
        );
        if entering {
            self.memory_stage = MemoryStage::Throttling;
            self.memory_stage_since = sample.now;
        }
        match self.memory_stage {
            MemoryStage::Throttling => {
                if !entering
                    && (self.levels.memory == Level::Critical
                        || !self.failed_memory_high.is_empty()
                        || sample.now - self.memory_stage_since
                            >= Duration::from_secs(self.memory_config.throttle_max_s))
                {
                    self.memory_stage = MemoryStage::StoppingIdleServers;
                    self.memory_stage_since = sample.now;
                    for agent in agents.iter().filter(|agent| {
                        agent.has_idle_dev_server && agent.state.treatment().has_live_scope
                    }) {
                        actions.push(Action::StopIdleDevServer(agent.id.clone()));
                    }
                } else if caps.delegated_memory {
                    self.throttle_background(sample, caps, agents, actions);
                }
            }
            MemoryStage::StoppingIdleServers => {
                // Allow time for the shutdown and sample again before evicting.
                if sample.now - self.memory_stage_since >= EVICTION_INTERVAL {
                    self.memory_stage = MemoryStage::Evicting;
                    self.plan_eviction(sample.now, agents, actions);
                }
            }
            MemoryStage::Evicting => self.plan_eviction(sample.now, agents, actions),
            MemoryStage::Green | MemoryStage::Blocking => {
                unreachable!("memory response has started")
            }
        }
    }

    fn throttle_background(
        &mut self,
        sample: PressureSample,
        caps: &Capabilities,
        agents: &[AgentPressure],
        actions: &mut Vec<Action>,
    ) {
        let mut swap_budget = if caps.memory_reclaim
            && caps.swap
            && !matches!(
                self.levels.swap,
                Metric::Value(Level::Elevated | Level::High)
            ) {
            sample.memory.swap_free.min(sample.memory.swap_total)
        } else {
            0
        };
        for agent in agents.iter().filter(|agent| {
            agent.priority == Priority::Background && agent.state.treatment().has_live_scope
        }) {
            let Metric::Value(current) = agent.memory_current else {
                continue;
            };
            if current == 0
                || self.memory_throttled.contains_key(&agent.id)
                || self.uncontrolled.contains(&agent.id)
            {
                continue;
            }
            self.memory_throttled.insert(agent.id.clone(), current);
            actions.push(Action::SetMemoryHigh {
                agent: agent.id.clone(),
                bytes: Some(current),
            });
            if let Metric::Value(room) = agent.swap_room_bytes {
                let bytes = (current / 4)
                    .min(MAX_RECLAIM_BYTES)
                    .min(room)
                    .min(swap_budget);
                if bytes != 0 {
                    actions.push(Action::Reclaim {
                        agent: agent.id.clone(),
                        bytes,
                    });
                    swap_budget -= bytes;
                }
            }
        }
    }

    fn plan_eviction(
        &mut self,
        now: Duration,
        agents: &[AgentPressure],
        actions: &mut Vec<Action>,
    ) {
        if self
            .last_eviction
            .is_some_and(|last| now - last < EVICTION_INTERVAL)
        {
            return;
        }
        let candidates: Vec<_> = agents
            .iter()
            .map(|agent| Candidate {
                id: agent.id.clone(),
                priority: agent.priority,
                state: agent.state,
                memory_current: agent.memory_current,
            })
            .collect();
        if let Some(victim) = pick_victim(&candidates) {
            actions.push(Action::Evict(victim.id.clone()));
            self.last_eviction = Some(now);
        }
    }

    fn handle_cpu(
        &mut self,
        now: Duration,
        caps: &Capabilities,
        agents: &[AgentPressure],
        actions: &mut Vec<Action>,
    ) {
        let Metric::Value(level) = self.levels.cpu else {
            self.cpu_cool_since = None;
            return;
        };

        let old = std::mem::replace(&mut self.cpu_level, level);
        if caps.delegated_cpu {
            if (old >= Level::Elevated) != (level >= Level::Elevated) {
                actions.push(Action::SetCpuWeight(
                    (level >= Level::Elevated).then_some(50),
                ));
            }
            if (old >= Level::High) != (level >= Level::High) {
                actions.push(Action::SetCpuMax(
                    (level >= Level::High).then_some((50_000, 100_000)),
                ));
            }
        }
        if level == Level::Critical {
            self.cpu_cool_since = None;
            if caps.cgroup_freeze && !self.admission_blocked {
                for agent in agents
                    .iter()
                    .filter(|agent| can_freeze_children(agent.priority, agent.state))
                {
                    if self.frozen.insert(agent.id.clone()) {
                        actions.push(Action::FreezeChildren(agent.id.clone()));
                    }
                }
            }
        } else if !self.frozen.is_empty() {
            let since = self.cpu_cool_since.get_or_insert(now);
            if now - *since >= Duration::from_secs(self.cpu_config.thaw_after_s) {
                self.thaw_children(actions);
            }
        }
    }

    fn thaw_children(&mut self, actions: &mut Vec<Action>) {
        actions.extend(
            std::mem::take(&mut self.frozen)
                .into_iter()
                .map(Action::ThawChildren),
        );
        self.cpu_cool_since = None;
    }

    fn handle_io(&mut self, caps: &Capabilities, actions: &mut Vec<Action>) {
        let Metric::Value(level) = self.levels.io else {
            return;
        };
        let restricted = level >= Level::Elevated;
        if restricted != self.io_restricted {
            self.io_restricted = restricted;
            if caps.delegated_io {
                actions.push(Action::SetIoWeight(restricted.then_some(50)));
            }
            actions.push(Action::SetGateTokenLimit(if restricted {
                self.base_tokens / 2
            } else {
                self.base_tokens
            }));
        }
    }
}

fn is_live(id: &AgentId, agents: &[AgentPressure]) -> bool {
    agents
        .iter()
        .any(|agent| agent.id == *id && agent.state.treatment().has_live_scope)
}

/// Classify a fresh memory and PSI sample without advancing the pressure policy.
pub fn memory_level(
    memory: HostMemory,
    memory_psi: Metric<Psi>,
    headroom: f64,
    config: MemoryPressureConfig,
) -> Level {
    let (whole, fractional) = scale_bytes(memory.total, headroom);
    let reserve = whole.saturating_add(u64::from(fractional));
    let available = memory.available;
    let (some, full) = psi_avgs(memory_psi).unwrap_or((0.0, 0.0));
    if full >= config.psi_full_avg10 || available < reserve.div_ceil(2) {
        Level::Critical
    } else if some >= config.psi_some_avg10 || available < reserve {
        Level::Elevated
    } else {
        Level::Green
    }
}

fn classify_cpu(psi: Metric<Psi>, critical: f64) -> Metric<Level> {
    let Some((some, _)) = psi_avgs(psi) else {
        return Metric::Unavailable;
    };
    Metric::Value(if some >= critical {
        Level::Critical
    } else if some >= critical * 0.75 {
        Level::High
    } else if some >= critical * 0.5 {
        Level::Elevated
    } else {
        Level::Green
    })
}

fn classify_io(psi: Metric<Psi>) -> Metric<Level> {
    let Some((some, full)) = psi_avgs(psi) else {
        return Metric::Unavailable;
    };
    Metric::Value(if full >= IO_FULL {
        Level::High
    } else if some >= IO_SOME {
        Level::Elevated
    } else {
        Level::Green
    })
}

fn psi_avgs(psi: Metric<Psi>) -> Option<(f64, f64)> {
    let Metric::Value(psi) = psi else { return None };
    let some = psi.some.avg10;
    let full = psi.full.map_or(0.0, |full| full.avg10);
    some.is_finite()
        .then_some((some, if full.is_finite() { full } else { 0.0 }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PsiLine;

    fn psi(some: f64, full: f64) -> Metric<Psi> {
        Metric::Value(Psi {
            some: PsiLine {
                avg10: some,
                ..PsiLine::default()
            },
            full: Some(PsiLine {
                avg10: full,
                ..PsiLine::default()
            }),
        })
    }

    fn sample(seconds: u64) -> PressureSample {
        PressureSample {
            now: Duration::from_secs(seconds),
            memory: HostMemory {
                total: 8192 * MIB,
                available: 4096 * MIB,
                swap_total: 1024 * MIB,
                swap_free: 1024 * MIB,
            },
            memory_psi: psi(0.0, 0.0),
            cpu_psi: psi(0.0, 0.0),
            io_psi: psi(0.0, 0.0),
        }
    }

    fn caps() -> Capabilities {
        Capabilities {
            delegated_cpu: true,
            delegated_io: true,
            delegated_memory: true,
            cgroup_freeze: true,
            memory_reclaim: true,
            swap: true,
            ..Capabilities::default()
        }
    }

    fn agent(name: &str, priority: Priority, state: AgentState) -> AgentPressure {
        AgentPressure {
            id: AgentId(name.into()),
            priority,
            state,
            memory_current: Metric::Value(256 * MIB),
            swap_room_bytes: Metric::Value(128 * MIB),
            has_idle_dev_server: false,
        }
    }

    #[test]
    fn critical_memory_blocks_throttles_stops_servers_then_evicts() {
        let mut controller = PressureController::new(&Config::default(), 8);
        let mut background = agent("background", Priority::Background, AgentState::Idle);
        background.has_idle_dev_server = true;
        let agents = [
            background.clone(),
            agent("interactive", Priority::Interactive, AgentState::Running),
        ];
        let mut tick = sample(0);
        tick.memory_psi = psi(11.0, 5.0);
        let plan = controller.tick(tick, &caps(), &agents);
        assert_eq!(plan.levels.memory, Level::Critical);
        assert_eq!(plan.memory_stage, MemoryStage::Throttling);
        assert_eq!(
            plan.actions,
            [
                Action::SetAdmissionBlocked(true),
                Action::SetMemoryHigh {
                    agent: background.id.clone(),
                    bytes: Some(256 * MIB)
                },
                Action::Reclaim {
                    agent: background.id.clone(),
                    bytes: 64 * MIB
                },
            ]
        );
        tick.now = Duration::from_secs(1);
        assert_eq!(
            controller.tick(tick, &caps(), &agents).actions,
            [Action::StopIdleDevServer(background.id.clone())]
        );
        tick.now = Duration::from_secs(2);
        let plan = controller.tick(tick, &caps(), &agents);
        assert_eq!(plan.memory_stage, MemoryStage::Evicting);
        assert_eq!(plan.actions, [Action::Evict(background.id)]);
        assert!(controller.tick(tick, &caps(), &agents).actions.is_empty());
    }

    #[test]
    fn cap_escalates_despite_low_psi_and_memory_recovery_clears_high() {
        let mut config = Config::default();
        config.pressure.memory.throttle_max_s = 3;
        let mut controller = PressureController::new(&config, 4);
        let mut background = agent("agent", Priority::Background, AgentState::Gated);
        background.has_idle_dev_server = true;
        let agents = [background.clone()];
        let mut tick = sample(0);
        tick.memory.available = 1100 * MIB;
        tick.memory_psi = Metric::Unavailable;
        assert_eq!(
            controller.tick(tick, &caps(), &agents).levels.memory,
            Level::Elevated
        );
        tick.now = Duration::from_secs(2);
        assert_eq!(
            controller.tick(tick, &caps(), &agents).memory_stage,
            MemoryStage::Throttling
        );
        tick.now = Duration::from_secs(3);
        let plan = controller.tick(tick, &caps(), &agents);
        assert_eq!(plan.memory_stage, MemoryStage::StoppingIdleServers);
        assert_eq!(
            plan.actions,
            [Action::StopIdleDevServer(background.id.clone())]
        );
        let plan = controller.tick(sample(4), &caps(), &agents);
        assert_eq!(plan.memory_stage, MemoryStage::Green);
        assert_eq!(
            plan.actions,
            [
                Action::SetAdmissionBlocked(false),
                Action::SetMemoryHigh {
                    agent: background.id,
                    bytes: None
                },
            ]
        );
    }

    #[test]
    fn reclaim_requires_host_and_cgroup_swap_room_and_respects_the_combined_budget() {
        let mut no_swap = agent("no-swap", Priority::Background, AgentState::Running);
        no_swap.swap_room_bytes = Metric::Value(0);
        let mut unknown = agent("unknown", Priority::Background, AgentState::Running);
        unknown.swap_room_bytes = Metric::Unavailable;
        let a = agent("a", Priority::Background, AgentState::Running);
        let b = agent("b", Priority::Background, AgentState::Running);
        let agents = [no_swap, unknown, a.clone(), b.clone()];
        let mut tick = sample(0);
        tick.memory.swap_free = 80 * MIB;
        tick.memory_psi = psi(10.0, 0.0);
        let plan = PressureController::new(&Config::default(), 4).tick(tick, &caps(), &agents);
        assert_eq!(
            plan.actions
                .iter()
                .filter(|action| matches!(action, Action::Reclaim { .. }))
                .collect::<Vec<_>>(),
            [
                &Action::Reclaim {
                    agent: a.id,
                    bytes: 64 * MIB
                },
                &Action::Reclaim {
                    agent: b.id,
                    bytes: 16 * MIB
                },
            ]
        );
        tick.memory.swap_free = 0;
        let plan = PressureController::new(&Config::default(), 4).tick(tick, &caps(), &agents);
        assert!(!plan
            .actions
            .iter()
            .any(|action| matches!(action, Action::Reclaim { .. })));
    }

    #[test]
    fn cpu_levels_order_weight_quota_and_child_only_freeze() {
        let mut controller = PressureController::new(&Config::default(), 4);
        let background = agent("background", Priority::Background, AgentState::Running);
        let agents = [
            background.clone(),
            agent("interactive", Priority::Interactive, AgentState::Idle),
        ];
        let mut tick = sample(0);
        tick.cpu_psi = psi(20.0, 0.0);
        assert_eq!(
            controller.tick(tick, &caps(), &agents).actions,
            [Action::SetCpuWeight(Some(50))]
        );
        tick.now = Duration::from_secs(1);
        tick.cpu_psi = psi(30.0, 0.0);
        assert_eq!(
            controller.tick(tick, &caps(), &agents).actions,
            [Action::SetCpuMax(Some((50_000, 100_000)))]
        );
        tick.now = Duration::from_secs(2);
        tick.cpu_psi = psi(40.0, 0.0);
        assert_eq!(
            controller.tick(tick, &caps(), &agents).actions,
            [Action::FreezeChildren(background.id)]
        );
    }

    #[test]
    fn freeze_is_never_started_during_memory_response_even_with_cpu_pressure() {
        let mut controller = PressureController::new(&Config::default(), 4);
        let background = agent("background", Priority::Background, AgentState::Running);
        let agents = [background.clone()];
        let mut tick = sample(0);
        tick.memory_psi = psi(10.0, 0.0);
        tick.cpu_psi = psi(40.0, 0.0);
        let plan = controller.tick(tick, &caps(), &agents);
        assert!(!plan
            .actions
            .iter()
            .any(|action| matches!(action, Action::FreezeChildren(_))));
        tick.memory_psi = psi(0.0, 0.0);
        tick.now = Duration::from_secs(1);
        assert!(controller
            .tick(tick, &caps(), &agents)
            .actions
            .contains(&Action::FreezeChildren(background.id)));
    }

    #[test]
    fn memory_pressure_thaws_children_before_stopping_or_evicting() {
        let mut controller = PressureController::new(&Config::default(), 4);
        let mut background = agent("background", Priority::Background, AgentState::Idle);
        background.has_idle_dev_server = true;
        let agents = [background.clone()];
        let mut tick = sample(0);
        tick.cpu_psi = psi(40.0, 0.0);
        let plan = controller.tick(tick, &caps(), &agents);
        assert!(plan
            .actions
            .contains(&Action::FreezeChildren(background.id.clone())));

        tick.now = Duration::from_secs(1);
        tick.memory_psi = psi(11.0, 5.0);
        let plan = controller.tick(tick, &caps(), &agents);
        assert_eq!(plan.levels.cpu, Metric::Value(Level::Critical));
        assert_eq!(
            plan.actions,
            [
                Action::SetAdmissionBlocked(true),
                Action::ThawChildren(background.id.clone()),
                Action::SetMemoryHigh {
                    agent: background.id.clone(),
                    bytes: Some(256 * MIB)
                },
                Action::Reclaim {
                    agent: background.id.clone(),
                    bytes: 64 * MIB
                },
            ]
        );
        tick.now = Duration::from_secs(2);
        assert_eq!(
            controller.tick(tick, &caps(), &agents).actions,
            [Action::StopIdleDevServer(background.id.clone())]
        );
        tick.now = Duration::from_secs(3);
        assert_eq!(
            controller.tick(tick, &caps(), &agents).actions,
            [Action::Evict(background.id)]
        );
    }

    #[test]
    fn thaw_requires_continuous_observed_cooldown_and_unavailable_breaks_it() {
        let mut controller = PressureController::new(&Config::default(), 4);
        let background = agent("background", Priority::Background, AgentState::Throttled);
        let agents = [background.clone()];
        let mut tick = sample(0);
        tick.cpu_psi = psi(40.0, 0.0);
        assert_eq!(
            controller.tick(tick, &caps(), &agents).actions,
            [
                Action::SetCpuWeight(Some(50)),
                Action::SetCpuMax(Some((50_000, 100_000))),
                Action::FreezeChildren(background.id.clone()),
            ]
        );
        assert_eq!(
            controller.tick(sample(1), &caps(), &agents).actions,
            [Action::SetCpuWeight(None), Action::SetCpuMax(None),]
        );
        let mut unknown = sample(20);
        unknown.cpu_psi = Metric::Unavailable;
        assert_eq!(
            controller.tick(unknown, &caps(), &agents).levels.cpu,
            Metric::Unavailable
        );
        assert!(controller
            .tick(sample(21), &caps(), &agents)
            .actions
            .is_empty());
        assert!(controller
            .tick(sample(50), &caps(), &agents)
            .actions
            .is_empty());
        assert!(controller
            .tick(sample(40), &caps(), &agents)
            .actions
            .is_empty());
        assert_eq!(
            controller.tick(sample(51), &caps(), &agents).actions,
            [Action::ThawChildren(background.id)]
        );
    }

    #[test]
    fn wsl_io_only_shrinks_gate_and_delegation_enables_io_weight() {
        let mut wsl = caps();
        wsl.delegated_io = false;
        let mut controller = PressureController::new(&Config::default(), 4);
        let mut tick = sample(0);
        tick.io_psi = psi(10.0, 0.0);
        assert_eq!(
            controller.tick(tick, &wsl, &[]).actions,
            [Action::SetGateTokenLimit(0)]
        );
        assert_eq!(
            controller.tick(sample(1), &wsl, &[]).actions,
            [Action::SetGateTokenLimit(1)]
        );

        let mut controller = PressureController::new(&Config::default(), 16);
        let mut tick = sample(0);
        tick.io_psi = psi(0.0, 5.0);
        assert_eq!(
            controller.tick(tick, &caps(), &[]).actions,
            [Action::SetIoWeight(Some(50)), Action::SetGateTokenLimit(2),]
        );
        assert_eq!(
            controller.tick(sample(1), &caps(), &[]).actions,
            [Action::SetIoWeight(None), Action::SetGateTokenLimit(4),]
        );
    }

    #[test]
    fn persistent_swap_growth_promotes_blocking_to_memory_response() {
        let mut controller = PressureController::new(&Config::default(), 4);
        let agents = [agent("agent", Priority::Background, AgentState::Running)];
        let first = controller.tick(sample(0), &caps(), &agents);
        assert_eq!(first.levels.swap, Metric::Unavailable);
        for time in 1..=6 {
            let mut tick = sample(time);
            tick.memory.swap_free -= time * SWAP_BYTES_PER_SECOND;
            let plan = controller.tick(tick, &caps(), &agents);
            assert_eq!(plan.levels.memory, Level::Green);
            if time == 1 {
                assert_eq!(plan.actions, [Action::SetAdmissionBlocked(true)]);
            }
            if time < 6 {
                assert_eq!(plan.levels.swap, Metric::Value(Level::Elevated));
                assert_eq!(plan.memory_stage, MemoryStage::Blocking);
            } else {
                assert_eq!(plan.levels.swap, Metric::Value(Level::High));
                assert_eq!(plan.memory_stage, MemoryStage::Throttling);
                assert_eq!(
                    plan.actions,
                    [Action::SetMemoryHigh {
                        agent: agents[0].id.clone(),
                        bytes: Some(256 * MIB)
                    }]
                );
            }
        }
        let plan = controller.tick(sample(7), &caps(), &agents);
        assert_eq!(plan.levels.swap, Metric::Value(Level::Green));
        assert_eq!(plan.memory_stage, MemoryStage::Green);
    }
    #[test]
    fn failed_actions_back_off_until_confirmed_or_superseded() {
        let mut config = Config::default();
        config.pressure.cpu.thaw_after_s = 1;
        let mut controller = PressureController::new(&config, 4);
        let agents = [agent(
            "background",
            Priority::Background,
            AgentState::Running,
        )];
        let id = agents[0].id.clone();
        let freeze = Action::FreezeChildren(id.clone());
        let thaw = Action::ThawChildren(id);
        let mut hot = sample(0);
        hot.cpu_psi = psi(100.0, 0.0);
        assert!(controller
            .tick(hot, &caps(), &agents)
            .actions
            .contains(&freeze));
        controller.record_outcome(freeze, true, Duration::ZERO);

        let mut cool = sample(1);
        cool.cpu_psi = psi(0.0, 0.0);
        controller.tick(cool, &caps(), &agents);
        cool.now += Duration::from_secs(1);
        assert!(controller
            .tick(cool, &caps(), &agents)
            .actions
            .contains(&thaw));
        controller.record_outcome(thaw.clone(), false, cool.now);
        cool.now += Duration::from_secs(1);
        assert!(controller
            .tick(cool, &caps(), &agents)
            .actions
            .contains(&thaw));
        controller.record_outcome(thaw.clone(), false, cool.now);
        cool.now += Duration::from_secs(1);
        assert!(!controller
            .tick(cool, &caps(), &agents)
            .actions
            .contains(&thaw));
        cool.now += Duration::from_secs(1);
        assert!(controller
            .tick(cool, &caps(), &agents)
            .actions
            .contains(&thaw));

        hot.now = cool.now + Duration::from_secs(1);
        assert!(!controller
            .tick(hot, &caps(), &agents)
            .actions
            .contains(&thaw));
        assert!(!controller.retry_pending(&thaw));
    }
}
