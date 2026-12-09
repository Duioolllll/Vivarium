//! The shared memory ledger for agent and build admission.

use std::{collections::BTreeMap, fmt, path::PathBuf, time::Duration};

use crate::{
    config::{AdmissionConfig, CapacityLostPolicy, MB},
    gate::GateKey,
    queue::Queue,
    AgentId, HostMemory, Metric, PlatformError, Priority, Psi, MIB,
};
use serde::{Deserialize, Serialize};

impl AdmissionConfig {
    /// The requested memory.max, in bytes. The kernel can round it down to a page boundary.
    pub fn memory_max_bytes(self, expected_peak_bytes: u64) -> u64 {
        scale_bytes(expected_peak_bytes, self.hard_limit_factor).0
    }

    /// Inflate the selected history sample, using the configured fallback when there is no history.
    pub fn estimate_bytes(self, historical_peak: Option<u64>) -> u64 {
        let peak = historical_peak.unwrap_or_else(|| self.default_estimate_mb.saturating_mul(MB));
        self.floor_bytes(self.inflate_bytes(peak))
    }

    pub fn inflate_bytes(self, peak: u64) -> u64 {
        let (bytes, fractional) = scale_bytes(peak, self.estimate_gamma);
        bytes.saturating_add(u64::from(fractional))
    }

    pub fn floor_bytes(self, bytes: u64) -> u64 {
        bytes.max(self.estimate_min_mb.saturating_mul(MB))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryControl {
    Max,
    High,
}

impl MemoryControl {
    pub fn file_name(self) -> &'static str {
        match self {
            Self::Max => "memory.max",
            Self::High => "memory.high",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CgroupMemoryLimit {
    pub path: PathBuf,
    pub control: MemoryControl,
    pub limit_bytes: u64,
    pub current_bytes: u64,
}

impl CgroupMemoryLimit {
    pub fn remaining_bytes(&self) -> i128 {
        i128::from(self.limit_bytes) - i128::from(self.current_bytes)
    }
}

/// Platform-neutral view of one admission domain (PLATFORM_BACKEND §3).
///
/// `domain` is opaque (on Linux, the absolute cgroup path as a string).
/// `limit_bytes: None` means the domain is unbounded (the host domain).
/// `current_bytes`/`a_bytes` are `Unavailable` when the platform cannot
/// read them; a domain with unavailable usage is *unknown* and admission
/// must fail closed for it (§2.11), never treat it as 0 or unbounded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionDomainSnapshot {
    pub domain: String,
    pub control: MemoryControl,
    pub limit_bytes: Option<u64>,
    pub current_bytes: Metric<u64>,
    pub a_bytes: Metric<i128>,
}

impl AdmissionDomainSnapshot {
    pub fn from_cgroup_limit(limit: &CgroupMemoryLimit) -> Self {
        Self {
            domain: limit.path.display().to_string(),
            control: limit.control,
            limit_bytes: Some(limit.limit_bytes),
            current_bytes: Metric::Value(limit.current_bytes),
            a_bytes: Metric::Value(limit.remaining_bytes()),
        }
    }

    /// The legacy cgroup-shaped view, when this snapshot has a finite
    /// limit and a measured usage. Host/unbounded or unknown domains
    /// have no legacy form.
    pub fn to_cgroup_limit(&self) -> Option<CgroupMemoryLimit> {
        Some(CgroupMemoryLimit {
            path: PathBuf::from(&self.domain),
            control: self.control,
            limit_bytes: self.limit_bytes?,
            current_bytes: match self.current_bytes {
                Metric::Value(current) => current,
                Metric::Unavailable => return None,
            },
        })
    }

    /// True when admission cannot decide for this domain (§2.11):
    /// usage or available bytes could not be read.
    pub fn is_unknown(&self) -> bool {
        matches!(self.current_bytes, Metric::Unavailable)
            || matches!(self.a_bytes, Metric::Unavailable)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum MemoryBound {
    MemAvailable,
    MemTotal,
    Cgroup(CgroupMemoryLimit),
    Unavailable,
}

impl fmt::Display for MemoryBound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MemAvailable => f.write_str("MemAvailable"),
            Self::MemTotal => f.write_str("MemTotal"),
            Self::Cgroup(limit) => {
                write!(f, "{} {}", limit.path.display(), limit.control.file_name())
            }
            Self::Unavailable => f.write_str("unavailable"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvailableMemory {
    pub bytes: i128,
    pub bound: MemoryBound,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TotalMemory {
    pub bytes: u64,
    pub bound: MemoryBound,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionBounds {
    pub available: AvailableMemory,
    pub total: TotalMemory,
    pub cgroup_fallback_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AdmissionSample {
    host: Option<HostMemory>,
    cgroup_limits: Vec<CgroupMemoryLimit>,
    pub cgroup_fallback_reason: Option<String>,
    pub memory_psi: Metric<Psi>,
    /// A snapshot domain reported unavailable usage: fail closed (§2.11).
    domain_metrics_unavailable: bool,
}

impl AdmissionSample {
    pub const UNAVAILABLE: Self = Self {
        host: None,
        cgroup_limits: Vec::new(),
        cgroup_fallback_reason: None,
        memory_psi: Metric::Unavailable,
        domain_metrics_unavailable: false,
    };

    pub fn from_cgroup(
        host: HostMemory,
        limits: Result<Vec<CgroupMemoryLimit>, PlatformError>,
    ) -> Self {
        Self::from_domains(
            host,
            limits.map(|limits| {
                limits
                    .iter()
                    .map(AdmissionDomainSnapshot::from_cgroup_limit)
                    .collect()
            }),
        )
    }

    /// Build a sample from platform-neutral domain snapshots. A domain
    /// whose usage is unavailable marks the whole sample fail-closed
    /// (`domain_metrics_unavailable`); finite measured domains still
    /// contribute their legacy bounds.
    pub fn from_domains(
        host: HostMemory,
        domains: Result<Vec<AdmissionDomainSnapshot>, PlatformError>,
    ) -> Self {
        let mut sample = Self::from(host);
        match domains {
            Ok(domains) => {
                if domains.iter().any(AdmissionDomainSnapshot::is_unknown) {
                    sample.domain_metrics_unavailable = true;
                    sample.cgroup_fallback_reason =
                        Some("domain_metrics_unavailable".to_owned());
                }
                sample.cgroup_limits =
                    domains.iter().filter_map(|domain| domain.to_cgroup_limit()).collect();
            }
            Err(error) => sample.cgroup_fallback_reason = Some(error.to_string()),
        }
        sample
    }

    /// True when a domain snapshot was unavailable and admission must
    /// fail closed (§2.11 "usage-unavailable domain refuses admission").
    pub fn domain_metrics_unavailable(&self) -> bool {
        self.domain_metrics_unavailable
    }

    /// Smallest total memory limit before headroom, for sizing history estimates.
    pub fn total_limit_bytes(&self) -> u64 {
        let host = self.host.map_or(0, |host| host.total);
        self.cgroup_limits
            .iter()
            .map(|limit| limit.limit_bytes)
            .fold(host, u64::min)
    }

    /// Smallest available memory measurement before headroom, for setup recommendations.
    pub fn min_available_bytes(&self) -> i128 {
        let host = self.host.map_or(0, |host| i128::from(host.available));
        self.cgroup_limits
            .iter()
            .map(CgroupMemoryLimit::remaining_bytes)
            .fold(host, i128::min)
    }
}

impl From<HostMemory> for AdmissionSample {
    fn from(host: HostMemory) -> Self {
        Self {
            host: Some(host),
            ..Self::UNAVAILABLE
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub id: AgentId,
    pub priority: Priority,
    pub expected_peak_bytes: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    Admitted,
    QueueOrder,
    MaxAgents,
    Pressure,
    Memory,
    ReservationExceedsCapacity,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admitted => "admitted",
            Self::QueueOrder => "queue_order",
            Self::MaxAgents => "max_agents",
            Self::Pressure => "pressure",
            Self::Memory => "memory",
            Self::ReservationExceedsCapacity => "reservation_exceeds_capacity",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReservationId {
    Agent(AgentId),
    Build(GateKey),
    LingeringBuild(String),
    /// A daemon-side reservation (Reserved/Starting) held in the admission
    /// ledger with `U_i = 0` until it is claimed into v0.1 agent accounting.
    Explicit(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Usage {
    pub id: ReservationId,
    pub r_bytes: u64,
    pub u_bytes: u64,
    pub remaining_bytes: u64,
    pub pending_start: bool,
    pub current_measured: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MemoryDecision {
    pub total: TotalMemory,
    pub a_bytes: i128,
    pub a_bound: MemoryBound,
    pub cgroup_fallback_reason: Option<String>,
    pub headroom: f64,
    pub h_bytes: f64,
    pub running: Vec<Usage>,
    pub sum_bytes: u128,
    pub external: BTreeMap<String, u64>,
    pub external_bytes: u128,
    pub r_new_bytes: u64,
    /// Whole-byte floor of the signed admission budget, including external reservations.
    pub available_for_new_bytes: i128,
    /// Smallest whole-byte floor of T - H across domains with no workloads or external usage.
    pub max_admittable_bytes: i128,
}

impl MemoryDecision {
    pub fn into_bounds(self) -> AdmissionBounds {
        AdmissionBounds {
            available: AvailableMemory {
                bytes: self.a_bytes,
                bound: self.a_bound,
            },
            total: self.total,
            cgroup_fallback_reason: self.cgroup_fallback_reason,
        }
    }

    pub fn fits(&self) -> bool {
        self.fits_bytes(self.r_new_bytes)
    }

    fn fits_bytes(&self, bytes: u64) -> bool {
        self.a_bound != MemoryBound::Unavailable
            && self.available_for_new_bytes >= i128::from(bytes)
    }

    pub fn exceeds_capacity(&self, bytes: u64) -> bool {
        self.total.bound != MemoryBound::Unavailable
            && i128::from(bytes) > self.max_admittable_bytes
    }

    pub fn capacity_diagnostic(&self) -> String {
        format!(
            "Reservation of {:.2} MiB exceeds admission capacity of {:.2} MiB. Lower memory_reserve_mb, raise the cgroup memory limit, or reduce headroom.",
            self.r_new_bytes as f64 / MIB as f64,
            self.max_admittable_bytes as f64 / MIB as f64,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Decision {
    pub id: AgentId,
    pub priority: Priority,
    pub memory: MemoryDecision,
    pub memory_max_bytes: u64,
    pub active_agents: usize,
    pub max_agents: usize,
    pub queue_position: usize,
    /// Number of times the head of the queue has been bypassed, including this decision.
    pub backfill_count: usize,
    pub blocked: bool,
    pub reason: Reason,
}

impl Decision {
    pub fn admitted(&self) -> bool {
        self.reason == Reason::Admitted
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum AdmissionError {
    #[error("agent already known: {0}")]
    Duplicate(AgentId),
    #[error("unknown explicit reservation: {0}")]
    UnknownExplicit(String),
}

#[derive(Debug)]
struct Pending {
    job: Job,
    evicted: bool,
    /// A-10: set while this ticket exceeds total capacity
    /// (`R_new > T_eff - H`); cleared when capacity fits it again.
    capacity_lost: bool,
    /// Queue-entry time on the admission clock (see [`Admission::touch`]).
    enqueued_at: Duration,
}

/// One daemon-side reservation held as `R_i` with `U_i = 0` (Reserved or
/// Starting). Claim flips `starting` only; it never adds a second `R_i`.
#[derive(Debug, Clone, Copy)]
struct ExplicitReservation {
    reserved_bytes: u64,
    starting: bool,
}

/// Snapshot of one queued ticket in effective queue order.
#[derive(Debug, Clone)]
struct OrderedPending {
    id: AgentId,
    priority: Priority,
    expected_peak_bytes: Option<u64>,
}

#[derive(Debug)]
struct Reservation {
    expected_peak: u64,
    /// None for a reservation awaiting launch, Unavailable for a missing sample.
    usage: Option<Metric<u64>>,
}

/// Keep a single instance in the daemon. All checks and reservation changes
/// require an exclusive borrow, including gate joins via the same memory ledger.
/// Supply a fresh host snapshot and matching usage samples before each decision.
#[derive(Debug)]
pub struct Admission {
    config: AdmissionConfig,
    queue: Queue<Pending>,
    backfills: BTreeMap<AgentId, usize>,
    agents: BTreeMap<AgentId, Reservation>,
    builds: BTreeMap<GateKey, Reservation>,
    lingering_builds: BTreeMap<String, Reservation>,
    external: BTreeMap<String, u64>,
    explicit: BTreeMap<String, ExplicitReservation>,
    blocked: bool,
    /// A-8 aging threshold; zero disables aging (v0.1 order).
    aging: Duration,
    /// Last observed monotonic time. Tickets stamp `enqueued_at` from it,
    /// so aging only advances when the caller reports time via
    /// [`Self::touch`] (or the `*_at` entry points).
    now: Duration,
}

impl Admission {
    pub fn new(config: AdmissionConfig) -> Self {
        Self {
            config,
            queue: Queue::default(),
            backfills: BTreeMap::new(),
            agents: BTreeMap::new(),
            builds: BTreeMap::new(),
            lingering_builds: BTreeMap::new(),
            external: BTreeMap::new(),
            explicit: BTreeMap::new(),
            blocked: false,
            aging: Duration::ZERO,
            now: Duration::ZERO,
        }
    }

    /// Report the current monotonic time (daemon: elapsed since start).
    /// Aging compares ticket wait against this clock.
    pub fn touch(&mut self, now: Duration) {
        if now > self.now {
            self.now = now;
        }
    }

    /// Set the A-8 aging threshold (from `scheduler.aging_s`; 0 = off).
    pub fn set_aging_s(&mut self, aging_s: u64) {
        self.aging = Duration::from_secs(aging_s);
    }

    pub fn aging_s(&self) -> u64 {
        self.aging.as_secs()
    }

    /// The A-10 policy from `admission.on_capacity_lost`.
    pub fn on_capacity_lost(&self) -> CapacityLostPolicy {
        self.config.on_capacity_lost
    }

    /// True while the queued ticket `id` cannot fit even with nothing else
    /// running (A-10 `capacity_lost`).
    pub fn is_capacity_lost(&self, id: &AgentId) -> bool {
        self.queue
            .iter()
            .any(|pending| pending.capacity_lost && pending.job.id == *id)
    }

    /// Queued tickets currently marked capacity-lost, with their estimates.
    pub fn capacity_lost_reservations(&self) -> impl Iterator<Item = (&AgentId, u64)> {
        self.queue
            .iter()
            .filter(|pending| pending.capacity_lost)
            .map(|pending| {
                (
                    &pending.job.id,
                    self.estimate(pending.job.expected_peak_bytes),
                )
            })
    }

    /// Hold a daemon-side reservation as `R_i` with `U_i = 0`. Returns
    /// false (and changes nothing) when the id is already held, so the
    /// same bytes can never be counted twice.
    pub fn reserve_explicit(&mut self, id: String, reserved_bytes: u64) -> bool {
        if self.explicit.contains_key(&id) {
            return false;
        }
        self.explicit.insert(
            id,
            ExplicitReservation {
                reserved_bytes,
                starting: false,
            },
        );
        true
    }

    /// Claim a Reserved explicit reservation: Reserved -> Starting with
    /// the same single `R_i` (A-4, no double counting). Returns false
    /// when the id is unknown or was already claimed.
    pub fn claim_explicit(&mut self, id: &str) -> bool {
        let Some(reservation) = self.explicit.get_mut(id) else {
            return false;
        };
        if reservation.starting {
            return false;
        }
        reservation.starting = true;
        true
    }

    /// Drop an explicit reservation (released/expired/rejected) from the
    /// ledger. Returns false when it was not held.
    pub fn release_explicit(&mut self, id: &str) -> bool {
        self.explicit.remove(id).is_some()
    }

    /// `(reserved_bytes, starting)` for a held explicit reservation.
    pub fn explicit(&self, id: &str) -> Option<(u64, bool)> {
        self.explicit
            .get(id)
            .map(|reservation| (reservation.reserved_bytes, reservation.starting))
    }

    /// Move a claimed explicit reservation into ordinary v0.1 agent
    /// accounting (Active), so its bytes are held exactly once.
    pub fn activate_explicit(
        &mut self,
        id: &str,
        agent: AgentId,
        usage: Metric<u64>,
    ) -> Result<(), AdmissionError> {
        self.ensure_new(&agent)?;
        let reservation = self
            .explicit
            .remove(id)
            .ok_or_else(|| AdmissionError::UnknownExplicit(id.to_string()))?;
        self.agents.insert(
            agent,
            Reservation {
                expected_peak: reservation.reserved_bytes,
                usage: Some(usage),
            },
        );
        Ok(())
    }

    pub fn set_blocked(&mut self, blocked: bool) {
        self.blocked = blocked;
    }

    pub fn is_blocked(&self) -> bool {
        self.blocked
    }

    pub fn set_external_reservation(&mut self, id: String, bytes: u64) {
        self.external.insert(id, bytes);
    }

    pub fn release_external(&mut self, id: &str) -> bool {
        self.external.remove(id).is_some()
    }

    pub fn set_lingering_build(&mut self, id: String, estimate: u64, current: Metric<u64>) {
        self.lingering_builds.insert(
            id,
            Reservation {
                expected_peak: match current {
                    Metric::Value(bytes) => bytes,
                    Metric::Unavailable => estimate,
                },
                usage: Some(current),
            },
        );
    }

    pub fn release_lingering_build(&mut self, id: &str) {
        self.lingering_builds.remove(id);
    }

    pub fn submit(
        &mut self,
        job: Job,
        sample: impl Into<AdmissionSample>,
    ) -> Result<Decision, AdmissionError> {
        self.ensure_new(&job.id)?;
        let id = job.id.clone();
        self.queue.push(
            job.priority,
            Pending {
                job,
                evicted: false,
                capacity_lost: false,
                enqueued_at: self.now,
            },
        );
        Ok(self
            .decide(&sample.into(), Some(&id), |_| true)
            .expect("the submitted job has a queue ticket"))
    }

    /// [`Self::submit`] at monotonic time `now` (for aging).
    pub fn submit_at(
        &mut self,
        job: Job,
        sample: impl Into<AdmissionSample>,
        now: Duration,
    ) -> Result<Decision, AdmissionError> {
        self.touch(now);
        self.submit(job, sample)
    }

    pub fn recheck(&mut self, id: &AgentId, sample: AdmissionSample) -> Option<Decision> {
        self.queue_position(id)?;
        self.decide(&sample, Some(id), |_| true)
    }

    /// [`Self::recheck`] at monotonic time `now` (for aging).
    pub fn recheck_at(
        &mut self,
        id: &AgentId,
        sample: AdmissionSample,
        now: Duration,
    ) -> Option<Decision> {
        self.touch(now);
        self.recheck(id, sample)
    }

    pub fn retry_next(&mut self, sample: impl Into<AdmissionSample>) -> Option<Decision> {
        self.retry_next_eligible(sample, |_| true)
    }

    /// [`Self::retry_next`] at monotonic time `now` (for aging).
    pub fn retry_next_at(
        &mut self,
        sample: impl Into<AdmissionSample>,
        now: Duration,
    ) -> Option<Decision> {
        self.touch(now);
        self.retry_next(sample)
    }

    /// Retry the queue while excluding jobs that cannot begin launch yet.
    /// An ineligible head pauses the retry. Reservations above total capacity
    /// keep their tickets but are skipped when selecting the head.
    pub fn retry_next_eligible(
        &mut self,
        sample: impl Into<AdmissionSample>,
        eligible: impl Fn(&AgentId) -> bool,
    ) -> Option<Decision> {
        self.decide(&sample.into(), None, eligible)
    }

    /// [`Self::retry_next_eligible`] at monotonic time `now` (for aging).
    pub fn retry_next_eligible_at(
        &mut self,
        sample: impl Into<AdmissionSample>,
        eligible: impl Fn(&AgentId) -> bool,
        now: Duration,
    ) -> Option<Decision> {
        self.touch(now);
        self.retry_next_eligible(sample, eligible)
    }

    pub fn has_queued(&self) -> bool {
        self.queue.peek().is_some()
    }

    pub fn queued_reservations(&self) -> impl Iterator<Item = (&AgentId, u64)> {
        self.queue.iter().map(|pending| {
            (
                &pending.job.id,
                self.estimate(pending.job.expected_peak_bytes),
            )
        })
    }

    pub fn uses_memory_psi(&self) -> bool {
        self.config.dynamic_headroom && self.config.pressure_beta > 0.0
    }

    pub fn queue_position(&self, id: &AgentId) -> Option<usize> {
        self.ordered_snapshot()
            .iter()
            .position(|pending| pending.id == *id)
            .map(|index| index + 1)
    }

    /// Tickets in effective order: interactive first, then background,
    /// except that a background ticket waiting longer than the aging
    /// threshold ranks with interactive (FIFO by enqueue time within the
    /// merged class). With aging off this is exactly the v0.1 order.
    fn ordered_snapshot(&self) -> Vec<OrderedPending> {
        let mut entries: Vec<(usize, &Pending)> = self.queue.iter().enumerate().collect();
        let aging = self.aging;
        let now = self.now;
        let class = |pending: &Pending| match pending.job.priority {
            Priority::Interactive => 0,
            Priority::Background => {
                let aged =
                    aging > Duration::ZERO && now.saturating_sub(pending.enqueued_at) > aging;
                if aged {
                    0
                } else {
                    1
                }
            }
        };
        entries.sort_by_key(|(index, pending)| (class(pending), pending.enqueued_at, *index));
        entries
            .into_iter()
            .map(|(_, pending)| OrderedPending {
                id: pending.job.id.clone(),
                priority: pending.job.priority,
                expected_peak_bytes: pending.job.expected_peak_bytes,
            })
            .collect()
    }

    pub fn is_evicted(&self, id: &AgentId) -> bool {
        self.queue
            .iter()
            .any(|pending| pending.evicted && pending.job.id == *id)
    }

    pub fn cancel(&mut self, id: &AgentId) -> bool {
        self.backfills.remove(id);
        self.queue.remove(|pending| pending.job.id == *id).is_some()
    }

    /// Account for a process that was already alive at daemon startup.
    pub fn recover(&mut self, job: Job, usage: Metric<u64>) -> Result<(), AdmissionError> {
        self.ensure_new(&job.id)?;
        let expected_peak = self.estimate(job.expected_peak_bytes);
        self.agents.insert(
            job.id.clone(),
            Reservation {
                expected_peak,
                usage: Some(usage),
            },
        );
        Ok(())
    }

    pub fn update_usage(&mut self, id: &AgentId, usage: Metric<u64>) -> bool {
        update_usage(self.agents.get_mut(id), usage)
    }

    /// Release only after the process exits, or after launch failed and cleanup
    /// confirmed that the workload never started or has stopped.
    pub fn finish(&mut self, id: &AgentId) -> bool {
        self.agents.remove(id).is_some()
    }

    /// Called after the eviction snapshot and termination have completed.
    /// Rejoin the tail of the original priority class.
    pub fn evict(&mut self, job: Job) -> bool {
        if !self.finish(&job.id) {
            return false;
        }
        self.queue.push(
            job.priority,
            Pending {
                job,
                evicted: true,
                capacity_lost: false,
                enqueued_at: self.now,
            },
        );
        true
    }

    pub(crate) fn build_active(&self, key: &GateKey) -> bool {
        self.builds.contains_key(key)
    }

    pub(crate) fn active_builds(&self) -> usize {
        self.builds.len()
    }

    pub(crate) fn reserve_build(&mut self, key: GateKey, decision: &MemoryDecision) {
        self.recover_build(key, decision.r_new_bytes);
    }

    pub(crate) fn recover_build(&mut self, key: GateKey, estimate: u64) {
        self.builds.insert(
            key,
            Reservation {
                expected_peak: estimate,
                usage: None,
            },
        );
    }

    pub(crate) fn update_build_usage(&mut self, key: &GateKey, usage: Metric<u64>) -> bool {
        update_usage(self.builds.get_mut(key), usage)
    }

    pub(crate) fn set_build_estimate(&mut self, key: &GateKey, estimate: u64) {
        if let Some(build) = self.builds.get_mut(key) {
            build.expected_peak = estimate;
        }
    }

    pub(crate) fn release_build(&mut self, key: &GateKey) -> bool {
        self.builds.remove(key).is_some()
    }

    pub fn check_memory(
        &self,
        sample: &AdmissionSample,
        expected_peak: Option<u64>,
    ) -> MemoryDecision {
        let running: Vec<_> =
            self.agents
                .iter()
                .map(|(id, reservation)| usage(ReservationId::Agent(id.clone()), reservation))
                .chain(self.builds.iter().map(|(key, reservation)| {
                    usage(ReservationId::Build(key.clone()), reservation)
                }))
                .chain(self.lingering_builds.iter().map(|(id, reservation)| {
                    usage(ReservationId::LingeringBuild(id.clone()), reservation)
                }))
                .chain(self.explicit.iter().map(|(id, reservation)| Usage {
                    id: ReservationId::Explicit(id.clone()),
                    r_bytes: reservation.reserved_bytes,
                    u_bytes: 0,
                    remaining_bytes: reservation.reserved_bytes,
                    pending_start: true,
                    current_measured: false,
                }))
                .collect();
        let sum_bytes = running
            .iter()
            .map(|usage| u128::from(usage.remaining_bytes))
            .sum::<u128>();
        let external_bytes = self
            .external
            .values()
            .copied()
            .map(u128::from)
            .sum::<u128>();
        let (mut a_bytes, mut total_bytes) = sample
            .host
            .map_or((0, 0), |host| (i128::from(host.available), host.total));
        let (mut h_bytes, headroom_ceiling) = self.headroom(total_bytes, &sample.memory_psi);
        let mut budget = a_bytes - headroom_ceiling;
        let mut max_admittable_bytes = i128::from(total_bytes) - headroom_ceiling;
        let mut binding_limit = None;
        for limit in &sample.cgroup_limits {
            let (headroom, ceiling) = self.headroom(limit.limit_bytes, &sample.memory_psi);
            let available = limit.remaining_bytes();
            let domain_budget = available - ceiling;
            if domain_budget < budget {
                budget = domain_budget;
                a_bytes = available;
                total_bytes = limit.limit_bytes;
                h_bytes = headroom;
                binding_limit = Some(limit);
            }
            max_admittable_bytes =
                max_admittable_bytes.min(i128::from(limit.limit_bytes) - ceiling);
        }
        let (a_bound, total_bound) = match binding_limit {
            Some(limit) => (
                MemoryBound::Cgroup(limit.clone()),
                MemoryBound::Cgroup(limit.clone()),
            ),
            None if sample.host.is_some() => (MemoryBound::MemAvailable, MemoryBound::MemTotal),
            None => (MemoryBound::Unavailable, MemoryBound::Unavailable),
        };
        // §2.11: a domain whose usage is unavailable is unknown; refuse
        // new admission (fail closed) instead of falling back to the host.
        let a_bound = if sample.domain_metrics_unavailable {
            MemoryBound::Unavailable
        } else {
            a_bound
        };

        // A - H - sum(max(0, R_i - U_i)), with the external reservations
        // subtracted separately. A and H come from the domain with the smallest
        // A - H. Rounding up H preserves the exact comparison to integer R_new.
        let available_for_new_bytes = budget - sum_bytes as i128 - external_bytes as i128;

        MemoryDecision {
            total: TotalMemory {
                bytes: total_bytes,
                bound: total_bound,
            },
            a_bytes,
            a_bound,
            cgroup_fallback_reason: sample.cgroup_fallback_reason.clone(),
            headroom: self.config.headroom,
            h_bytes,
            running,
            sum_bytes,
            external: self.external.clone(),
            external_bytes,
            r_new_bytes: self.estimate(expected_peak),
            available_for_new_bytes,
            max_admittable_bytes,
        }
    }

    /// Decision for a ticket the reject policy just removed (A-10): the
    /// ticket is gone, but the caller still gets the refusal in the
    /// ordinary admission event path.
    fn rejected_decision(
        &self,
        memory: &MemoryDecision,
        entry: &OrderedPending,
        position: usize,
    ) -> Decision {
        let mut memory = memory.clone();
        memory.r_new_bytes = self.estimate(entry.expected_peak_bytes);
        Decision {
            id: entry.id.clone(),
            priority: entry.priority,
            memory_max_bytes: self.config.memory_max_bytes(memory.r_new_bytes),
            memory,
            active_agents: self.agents.len(),
            max_agents: self.config.max_agents,
            queue_position: position + 1,
            backfill_count: 0,
            blocked: self.blocked,
            reason: Reason::ReservationExceedsCapacity,
        }
    }

    fn decide(
        &mut self,
        sample: &AdmissionSample,
        requested: Option<&AgentId>,
        eligible: impl Fn(&AgentId) -> bool,
    ) -> Option<Decision> {
        self.queue.peek()?;
        let mut memory = self.check_memory(sample, None);
        // A-10: refresh the capacity-lost flag of every ticket against
        // `R_new > T_eff - H`. With the wait policy the ticket stays (its
        // flag clears when capacity fits it again); with reject the ticket
        // is removed here and reported through a synthetic decision below.
        let before = self.ordered_snapshot();
        let default_estimate = self.config.estimate_bytes(None);
        for pending in self.queue.iter_mut() {
            let estimate = pending.job.expected_peak_bytes.unwrap_or(default_estimate);
            pending.capacity_lost = memory.exceeds_capacity(estimate);
        }
        let mut rejected_head: Option<(usize, OrderedPending)> = None;
        if self.config.on_capacity_lost == CapacityLostPolicy::Reject {
            for (position, entry) in before.iter().enumerate() {
                let estimate = self.estimate(entry.expected_peak_bytes);
                if memory.exceeds_capacity(estimate) {
                    if rejected_head.is_none() {
                        rejected_head = Some((position, entry.clone()));
                    }
                    self.queue.remove(|pending| pending.job.id == entry.id);
                    self.backfills.remove(&entry.id);
                }
            }
            if let Some(id) = requested {
                if let Some((position, entry)) = before
                    .iter()
                    .enumerate()
                    .find(|(_, entry)| &entry.id == id)
                    .filter(|(_, entry)| {
                        memory.exceeds_capacity(self.estimate(entry.expected_peak_bytes))
                    })
                {
                    return Some(self.rejected_decision(&memory, entry, position));
                }
            }
            if self.queue.peek().is_none() {
                return rejected_head
                    .map(|(position, entry)| self.rejected_decision(&memory, &entry, position));
            }
        }
        // Leave all tickets in place so a reservation that becomes possible
        // again retains its priority and FIFO position.
        let ordered = self.ordered_snapshot();
        let mut possible = ordered.iter().enumerate().filter(|(_, pending)| {
            !memory.exceeds_capacity(self.estimate(pending.expected_peak_bytes))
        });
        let head = possible.next();
        let (head_index, head_pending) = head.unwrap_or((0, &ordered[0]));
        let head_id = &head_pending.id;
        if !eligible(head_id) {
            return None;
        }
        let mut backfill_count = head
            .and_then(|_| self.backfills.get(head_id))
            .copied()
            .unwrap_or_default();
        let active_agents = self.agents.len();
        let head_estimate = self.estimate(head_pending.expected_peak_bytes);
        let head_reason = if head.is_none() {
            Reason::ReservationExceedsCapacity
        } else if active_agents >= self.config.max_agents {
            Reason::MaxAgents
        } else if self.blocked {
            Reason::Pressure
        } else if !memory.fits_bytes(head_estimate) {
            Reason::Memory
        } else {
            Reason::Admitted
        };
        let backfill = if head_reason == Reason::Memory
            && backfill_count < self.config.backfill_limit
            && memory.fits_bytes(0)
        {
            possible.find(|(_, pending)| {
                let estimate = self.estimate(pending.expected_peak_bytes);
                memory.fits_bytes(estimate) && eligible(&pending.id)
            })
        } else {
            None
        };
        drop(possible);
        let (index, pending) = if let Some(id) = requested {
            ordered
                .iter()
                .enumerate()
                .find(|(_, pending)| &pending.id == id)
                .expect("the job has a queue ticket")
        } else {
            backfill.unwrap_or((head_index, head_pending))
        };
        memory.r_new_bytes = self.estimate(pending.expected_peak_bytes);
        let reason = if memory.exceeds_capacity(memory.r_new_bytes) {
            Reason::ReservationExceedsCapacity
        } else if index == head_index {
            head_reason
        } else if backfill.is_some_and(|(position, _)| position == index) {
            backfill_count += 1;
            self.backfills.insert(head_id.clone(), backfill_count);
            Reason::Admitted
        } else {
            Reason::QueueOrder
        };
        let decision = Decision {
            id: pending.id.clone(),
            priority: pending.priority,
            memory_max_bytes: self.config.memory_max_bytes(memory.r_new_bytes),
            memory,
            active_agents,
            max_agents: self.config.max_agents,
            queue_position: index + 1,
            backfill_count,
            blocked: self.blocked,
            reason,
        };
        if decision.admitted() {
            self.queue.remove(|pending| pending.job.id == decision.id);
            self.backfills.remove(&decision.id);
            self.agents.insert(
                decision.id.clone(),
                Reservation {
                    expected_peak: decision.memory.r_new_bytes,
                    usage: None,
                },
            );
        }
        Some(decision)
    }

    fn ensure_new(&self, id: &AgentId) -> Result<(), AdmissionError> {
        if self.agents.contains_key(id) || self.queue_position(id).is_some() {
            return Err(AdmissionError::Duplicate(id.clone()));
        }
        Ok(())
    }

    fn estimate(&self, expected_peak: Option<u64>) -> u64 {
        expected_peak.unwrap_or_else(|| self.config.estimate_bytes(None))
    }

    fn headroom(&self, total: u64, memory_psi: &Metric<Psi>) -> (f64, i128) {
        let base = self.config.headroom * total as f64;
        let (whole, fractional) = scale_bytes(total, self.config.headroom);
        let ceiling = i128::from(whole) + i128::from(fractional);
        if !self.config.dynamic_headroom {
            return (base, ceiling);
        }

        let min = self.config.headroom_min_mb.saturating_mul(MB);
        let pressure = match memory_psi {
            Metric::Value(psi) => (psi.some.avg10 / 100.0).clamp(0.0, 1.0),
            Metric::Unavailable => 0.0,
        };
        let pressure_headroom = total as f64 * (self.config.pressure_beta * pressure);
        let headroom = base.max(min as f64) + pressure_headroom;
        let mut ceiling = ceiling.max(i128::from(min));
        if pressure_headroom > 0.0 {
            // A whole-byte request must fit after rounding the total headroom up.
            // Reserving more than u64::MAX bytes leaves no admissible budget.
            let dynamic_ceiling = (headroom.ceil() as u128).min(u128::from(u64::MAX) + 1);
            ceiling = ceiling.max(dynamic_ceiling as i128);
        }
        (headroom, ceiling)
    }
}

fn update_usage(reservation: Option<&mut Reservation>, usage: Metric<u64>) -> bool {
    let Some(reservation) = reservation else {
        return false;
    };
    reservation.usage = Some(usage);
    true
}

fn usage(id: ReservationId, reservation: &Reservation) -> Usage {
    let measured = match reservation.usage {
        Some(Metric::Value(bytes)) => Some(bytes),
        _ => None,
    };
    let u_bytes = measured.unwrap_or(0);
    Usage {
        id,
        r_bytes: reservation.expected_peak,
        u_bytes,
        remaining_bytes: reservation.expected_peak.saturating_sub(u_bytes),
        pending_start: reservation.usage.is_none(),
        current_measured: measured.is_some(),
    }
}

/// Multiply an integer byte count by the decimal spelling of a configured factor,
/// returning the whole part and whether any fractional bytes remain. Processing the
/// fractional digits right to left needs no unbounded power-of-ten denominator.
pub(crate) fn scale_bytes(bytes: u64, factor: f64) -> (u64, bool) {
    let decimal = factor.to_string();
    let (whole, digits) = decimal.split_once('.').unwrap_or((&decimal, ""));
    let mut fraction = 0_u128;
    let mut has_fraction = false;
    for digit in digits.bytes().rev() {
        let product = u128::from(bytes) * u128::from(digit - b'0') + fraction;
        fraction = product / 10;
        has_fraction |= product % 10 != 0;
    }
    let whole = if bytes == 0 {
        0
    } else {
        whole
            .parse::<u64>()
            .unwrap_or(u64::MAX)
            .saturating_mul(bytes)
    };
    (whole.saturating_add(fraction as u64), has_fraction)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Priority::{Background, Interactive};

    fn job(id: impl ToString, priority: Priority, peak: Option<u64>) -> Job {
        Job {
            id: AgentId(id.to_string()),
            priority,
            expected_peak_bytes: peak,
        }
    }

    #[test]
    fn domain_snapshot_round_trips_and_unknown_usage_fails_closed() {
        let limit = CgroupMemoryLimit {
            path: "/sys/fs/cgroup/user.slice".into(),
            control: MemoryControl::High,
            limit_bytes: 10_000,
            current_bytes: 2_500,
        };
        let snapshot = AdmissionDomainSnapshot::from_cgroup_limit(&limit);
        assert_eq!(snapshot.domain, "/sys/fs/cgroup/user.slice");
        assert_eq!(snapshot.limit_bytes, Some(10_000));
        assert_eq!(snapshot.current_bytes, Metric::Value(2_500));
        assert_eq!(snapshot.a_bytes, Metric::Value(7_500));
        assert!(!snapshot.is_unknown());
        assert_eq!(snapshot.to_cgroup_limit(), Some(limit));

        let mut admission = Admission::new(AdmissionConfig::default());
        // Usage unavailable in one domain: admission refuses (fail closed).
        let unknown = AdmissionDomainSnapshot {
            current_bytes: Metric::Unavailable,
            a_bytes: Metric::Unavailable,
            ..snapshot.clone()
        };
        assert!(unknown.is_unknown());
        assert_eq!(unknown.to_cgroup_limit(), None);
        let sample = AdmissionSample::from_domains(
            host(16_000, 12_000),
            Ok(vec![unknown]),
        );
        assert!(sample.domain_metrics_unavailable());
        let decision = admission.check_memory(&sample, Some(1024));
        assert!(!decision.fits(), "unknown domain must refuse admission");
        assert_eq!(decision.a_bound, MemoryBound::Unavailable);
        assert_eq!(
            sample.cgroup_fallback_reason.as_deref(),
            Some("domain_metrics_unavailable")
        );

        // PSI unavailable alone does not block admission (§2.11).
        let mut sample = AdmissionSample::from_domains(
            host(16_000 * MB, 12_000 * MB),
            Ok(vec![AdmissionDomainSnapshot::from_cgroup_limit(
                &CgroupMemoryLimit {
                    path: "/sys/fs/cgroup/user.slice".into(),
                    control: MemoryControl::Max,
                    limit_bytes: 16_000 * MB,
                    current_bytes: 0,
                },
            )]),
        );
        sample.memory_psi = Metric::Unavailable;
        let decision = admission.check_memory(&sample, Some(1024 * MB));
        assert!(decision.fits(), "PSI-only unavailable stays decidable");
    }

    fn host(total: u64, available: u64) -> HostMemory {
        HostMemory {
            total,
            available,
            swap_total: 0,
            swap_free: 0,
        }
    }

    #[test]
    fn design_example_allows_three_runs_and_queues_three() {
        let mut admission = Admission::new(AdmissionConfig::default());
        let host = host(16_000 * MB, 12_000 * MB);
        let mut reasons = Vec::new();
        for id in 0..6 {
            let decision = admission
                .submit(job(id, Background, Some(2500 * MB)), host)
                .unwrap();
            assert_eq!(decision.memory.h_bytes, (2400 * MB) as f64);
            assert_eq!(decision.memory.a_bound, MemoryBound::MemAvailable);
            assert_eq!(decision.memory_max_bytes, 5000 * MB);
            reasons.push(decision.reason);
        }
        assert_eq!(
            reasons,
            [
                Reason::Admitted,
                Reason::Admitted,
                Reason::Admitted,
                Reason::Memory,
                Reason::QueueOrder,
                Reason::QueueOrder,
            ]
        );
        assert_eq!(admission.queue_position(&AgentId("5".into())), Some(3));
    }

    #[test]
    fn tighter_cgroup_headroom_sets_a_and_can_queue_an_agent() {
        let mut admission = Admission::new(AdmissionConfig::default());
        let host = host(16_000 * MB, 12_000 * MB);
        let limit = CgroupMemoryLimit {
            path: "/sys/fs/cgroup/user.slice".into(),
            control: MemoryControl::High,
            limit_bytes: 6_000 * MB,
            current_bytes: 2_000 * MB,
        };
        let sample = AdmissionSample::from_cgroup(host, Ok(vec![limit.clone()]));
        let decision = admission
            .submit(job("new", Interactive, Some(3500 * MB)), sample)
            .unwrap();
        assert_eq!(decision.memory.a_bytes, i128::from(4_000 * MB));
        assert_eq!(decision.memory.a_bound, MemoryBound::Cgroup(limit.clone()));
        assert_eq!(
            decision.memory.total.bound,
            MemoryBound::Cgroup(limit.clone())
        );
        assert_eq!(decision.memory.h_bytes, (900 * MB) as f64);
        assert_eq!(decision.reason, Reason::Memory);

        let looser = CgroupMemoryLimit {
            limit_bytes: 15_000 * MB,
            ..limit
        };
        let sample = AdmissionSample::from_cgroup(host, Ok(vec![looser]));
        let decision = admission.retry_next(sample).unwrap();
        assert_eq!(decision.memory.a_bytes, i128::from(12_000 * MB));
        assert_eq!(decision.memory.a_bound, MemoryBound::MemAvailable);
        assert_eq!(decision.memory.total.bound, MemoryBound::MemTotal);
        assert_eq!(decision.memory.h_bytes, (2400 * MB) as f64);
        assert!(decision.admitted());
    }

    #[test]
    fn host_headroom_cannot_be_replaced_by_a_smaller_cgroup_headroom() {
        let admission = Admission::new(AdmissionConfig {
            headroom: 0.25,
            ..AdmissionConfig::default()
        });
        let sample = AdmissionSample::from_cgroup(
            host(16 * 1024 * MIB, 4 * 1024 * MIB),
            Ok(vec![CgroupMemoryLimit {
                path: "/sys/fs/cgroup/user.slice".into(),
                control: MemoryControl::Max,
                limit_bytes: 8 * 1024 * MIB,
                current_bytes: 0,
            }]),
        );
        let memory = admission.check_memory(&sample, Some(1536 * MIB));
        assert!(!memory.fits());
        assert_eq!(memory.a_bound, MemoryBound::MemAvailable);
        assert_eq!(memory.total.bound, MemoryBound::MemTotal);
        assert_eq!(memory.h_bytes, (4 * 1024 * MIB) as f64);
        assert_eq!(memory.available_for_new_bytes, 0);
        assert_eq!(memory.max_admittable_bytes, i128::from(6 * 1024 * MIB));
        assert!(!memory.exceeds_capacity(6 * 1024 * MIB));
        assert!(memory.exceeds_capacity(6 * 1024 * MIB + 1));
    }

    #[test]
    fn nested_cgroups_can_bind_available_budget_and_capacity_separately() {
        let admission = Admission::new(AdmissionConfig {
            headroom: 0.25,
            ..AdmissionConfig::default()
        });
        let parent = CgroupMemoryLimit {
            path: "/sys/fs/cgroup/user.slice".into(),
            control: MemoryControl::High,
            limit_bytes: 12 * 1024 * MIB,
            current_bytes: 7680 * MIB,
        };
        let child = CgroupMemoryLimit {
            path: parent.path.join("vivarium.slice"),
            control: MemoryControl::Max,
            limit_bytes: 4 * 1024 * MIB,
            current_bytes: 0,
        };
        let sample = AdmissionSample::from_cgroup(
            host(16 * 1024 * MIB, 12 * 1024 * MIB),
            Ok(vec![child, parent.clone()]),
        );
        let memory = admission.check_memory(&sample, Some(1536 * MIB));
        assert!(memory.fits());
        assert_eq!(memory.a_bytes, i128::from(4608 * MIB));
        assert_eq!(memory.h_bytes, (3 * 1024 * MIB) as f64);
        assert_eq!(memory.a_bound, MemoryBound::Cgroup(parent.clone()));
        assert_eq!(memory.total.bound, MemoryBound::Cgroup(parent));
        assert_eq!(memory.available_for_new_bytes, i128::from(1536 * MIB));
        assert_eq!(memory.max_admittable_bytes, i128::from(3 * 1024 * MIB));
    }

    #[test]
    fn two_default_reservations_compete_for_a_two_and_a_half_gib_slice() {
        let mut admission = Admission::new(AdmissionConfig::default());
        let slice = CgroupMemoryLimit {
            path: "/sys/fs/cgroup/user.slice/vivarium.slice".into(),
            control: MemoryControl::Max,
            limit_bytes: 2560 * crate::MIB,
            current_bytes: 0,
        };
        let sample =
            AdmissionSample::from_cgroup(host(8 * 1024 * MIB, 6000 * MB), Ok(vec![slice.clone()]));
        let first = admission
            .submit(job("first", Interactive, None), sample.clone())
            .unwrap();
        assert_eq!(first.memory.r_new_bytes, 1500 * MB);
        assert_eq!(first.memory.total.bound, MemoryBound::Cgroup(slice));
        assert_eq!(first.memory.h_bytes, (384 * crate::MIB) as f64);
        assert_eq!(first.memory.max_admittable_bytes, i128::from(2176 * MIB));
        assert!(first.admitted());
        let second = admission
            .submit(job("second", Interactive, None), sample)
            .unwrap();
        assert_eq!(second.memory.sum_bytes, u128::from(1500 * MB));
        assert_eq!(second.reason, Reason::Memory);
    }

    #[test]
    fn dynamic_headroom_adds_clamped_psi_to_the_configured_minimum() {
        let config = AdmissionConfig {
            dynamic_headroom: true,
            headroom_min_mb: 3000,
            pressure_beta: 0.5,
            ..AdmissionConfig::default()
        };
        let host = host(20_000 * MB, 14_100 * MB);
        let slice = CgroupMemoryLimit {
            path: "/sys/fs/cgroup/vivarium.slice".into(),
            control: MemoryControl::High,
            limit_bytes: 16_000 * MB,
            current_bytes: 4_000 * MB,
        };
        let admission = Admission::new(config);
        for (avg10, expected_mb) in [(None, 3000), (Some(20.0), 4600), (Some(120.0), 11000)] {
            let sample = AdmissionSample {
                memory_psi: avg10.map_or(Metric::Unavailable, |avg10| {
                    Metric::Value(Psi {
                        some: crate::PsiLine {
                            avg10,
                            ..Default::default()
                        },
                        ..Psi::default()
                    })
                }),
                ..AdmissionSample::from_cgroup(host, Ok(vec![slice.clone()]))
            };
            let memory = admission.check_memory(&sample, Some(2_500 * MB));
            assert_eq!(memory.h_bytes, (expected_mb * MB) as f64);
            assert_eq!(memory.fits(), expected_mb <= 9500);

            let static_admission = Admission::new(AdmissionConfig {
                dynamic_headroom: false,
                ..config
            });
            let memory = static_admission.check_memory(&sample, Some(2_500 * MB));
            assert_eq!(memory.h_bytes, (2400 * MB) as f64);
        }
    }

    #[test]
    fn dynamic_headroom_can_make_the_larger_domain_bind_capacity() {
        let admission = Admission::new(AdmissionConfig {
            headroom: 0.25,
            dynamic_headroom: true,
            pressure_beta: 1.0,
            ..AdmissionConfig::default()
        });
        let sample = AdmissionSample {
            memory_psi: Metric::Value(Psi {
                some: crate::PsiLine {
                    avg10: 100.0,
                    ..Default::default()
                },
                ..Psi::default()
            }),
            ..AdmissionSample::from_cgroup(
                host(16 * 1024 * MIB, 16 * 1024 * MIB),
                Ok(vec![CgroupMemoryLimit {
                    path: "/sys/fs/cgroup/user.slice".into(),
                    control: MemoryControl::Max,
                    limit_bytes: 8 * 1024 * MIB,
                    current_bytes: 0,
                }]),
            )
        };
        let memory = admission.check_memory(&sample, None);
        assert_eq!(memory.h_bytes, (20 * 1024 * MIB) as f64);
        assert_eq!(memory.a_bound, MemoryBound::MemAvailable);
        assert_eq!(memory.max_admittable_bytes, -i128::from(4 * 1024 * MIB));
    }

    #[test]
    fn concurrent_submissions_cannot_double_spend_a_reservation() {
        use std::sync::{Barrier, Mutex};

        let admission = Mutex::new(Admission::new(AdmissionConfig::default()));
        let barrier = Barrier::new(2);
        let sample = host(8_000 * MB, 3_000 * MB);
        std::thread::scope(|scope| {
            let try_submit = |id| {
                barrier.wait();
                admission
                    .lock()
                    .unwrap()
                    .submit(job(id, Background, None), sample)
                    .unwrap()
            };
            let one = scope.spawn(move || try_submit(1));
            let two = scope.spawn(move || try_submit(2));
            let results = [one.join().unwrap(), two.join().unwrap()];
            assert_eq!(
                results
                    .iter()
                    .filter(|decision| decision.admitted())
                    .count(),
                1
            );
            let blocked = results
                .iter()
                .find(|decision| !decision.admitted())
                .unwrap();
            assert_eq!(blocked.reason, Reason::Memory);
            let reserved = &blocked.memory.running[0];
            assert_eq!(reserved.u_bytes, 0);
            assert_eq!(reserved.r_bytes, 1500 * MB);
            assert!(reserved.pending_start);
        });
    }

    #[test]
    fn clamps_remaining_reservations_when_usage_exceeds_expected_peak() {
        let mut admission = Admission::new(AdmissionConfig::default());
        let first = job("a", Background, Some(2500 * MB));
        assert!(admission
            .submit(first.clone(), host(16_000 * MB, 12_000 * MB))
            .unwrap()
            .admitted());
        assert!(admission.update_usage(&first.id, Metric::Value(3000 * MB)));
        let decision = admission
            .submit(job("b", Background, None), host(16_000 * MB, 3800 * MB))
            .unwrap();
        let usage = &decision.memory.running[0];
        assert_eq!(usage.u_bytes, 3000 * MB);
        assert_eq!(usage.remaining_bytes, 0);
        assert_eq!(decision.memory.sum_bytes, 0);
        assert!(usage.current_measured);
        assert_eq!(decision.reason, Reason::Memory);
    }

    #[test]
    fn interactive_precedes_background_and_fifo_holds_within_each_class() {
        let mut admission = Admission::new(AdmissionConfig::default());
        let busy = host(16_000 * MB, 2400 * MB);
        for (id, priority) in [
            ("b1", Background),
            ("b2", Background),
            ("i1", Interactive),
            ("i2", Interactive),
        ] {
            assert!(!admission
                .submit(job(id, priority, None), busy)
                .unwrap()
                .admitted());
        }
        let roomy = host(16_000 * MB, 12_000 * MB);
        for expected in ["i1", "i2", "b1", "b2"] {
            let next = admission.retry_next(roomy).unwrap();
            assert_eq!(next.id.0, expected);
            assert!(next.admitted());
        }
        assert!(admission.retry_next(roomy).is_none());
    }

    #[test]
    fn oversized_head_yields_without_spending_backfills_and_keeps_its_place() {
        let mut admission = Admission::new(AdmissionConfig::default());
        let idle = host(100, 100);
        let oversized = job("oversized", Interactive, Some(90));
        assert_eq!(
            admission.submit(oversized.clone(), idle).unwrap().reason,
            Reason::ReservationExceedsCapacity
        );
        for index in 0..5 {
            let decision = admission
                .submit(job(index, Interactive, Some(10)), host(100, 15))
                .unwrap();
            assert!(!decision.admitted());
        }
        for index in 0..5 {
            let decision = admission.retry_next(idle).unwrap();
            assert_eq!(decision.id.0, index.to_string());
            assert!(decision.admitted());
            assert_eq!(decision.backfill_count, 0);
        }
        let decision = admission.retry_next(idle).unwrap();
        assert_eq!(decision.id, oversized.id);
        assert_eq!(decision.reason, Reason::ReservationExceedsCapacity);
        assert_eq!(decision.queue_position, 1);

        let next = job("next", Interactive, Some(50));
        assert!(!admission.submit(next.clone(), idle).unwrap().admitted());
        let roomy = host(300, 300);
        let decision = admission.retry_next(roomy).unwrap();
        assert_eq!(decision.id, oversized.id);
        assert!(decision.admitted());
        let decision = admission.retry_next(roomy).unwrap();
        assert_eq!(decision.id, next.id);
        assert!(decision.admitted());
    }

    #[test]
    fn oversized_ticket_leaves_backfill_budget_with_the_first_feasible_head() {
        let mut admission = Admission::new(AdmissionConfig {
            backfill_limit: 1,
            ..AdmissionConfig::default()
        });
        let limited = host(100, 40);
        for (id, bytes, reason) in [
            ("oversized", 90, Reason::ReservationExceedsCapacity),
            ("head", 50, Reason::Memory),
            ("small", 10, Reason::Admitted),
            ("waiting", 10, Reason::QueueOrder),
        ] {
            let decision = admission
                .submit(job(id, Interactive, Some(bytes)), limited)
                .unwrap();
            assert_eq!(decision.reason, reason);
        }
        let decision = admission.retry_next(limited).unwrap();
        assert_eq!(decision.id.0, "head");
        assert_eq!(decision.reason, Reason::Memory);
        assert_eq!(decision.backfill_count, 1);
    }

    #[test]
    fn backfill_stops_at_the_heads_limit_and_resets_after_admission() {
        let mut admission = Admission::new(AdmissionConfig::default());
        let limited = host(100, 40);
        let head = job("head", Interactive, Some(50));
        assert_eq!(
            admission.submit(head.clone(), limited).unwrap().reason,
            Reason::Memory
        );
        for count in 1..=3 {
            let small = job(count, Background, Some(25));
            let decision = admission.submit(small.clone(), limited).unwrap();
            assert!(decision.admitted());
            assert_eq!(decision.memory.available_for_new_bytes, 25);
            assert_eq!(decision.queue_position, 2);
            assert_eq!(decision.backfill_count, count);
            assert!(admission.finish(&small.id));
        }

        let next_head = job("next head", Background, Some(50));
        let next = job("next", Background, Some(25));
        for job in [next_head.clone(), next.clone()] {
            let decision = admission.submit(job, limited).unwrap();
            assert_eq!(decision.reason, Reason::QueueOrder);
            assert_eq!(decision.backfill_count, 3);
        }
        assert_eq!(admission.retry_next(limited).unwrap().id, head.id);
        assert!(admission.retry_next(host(100, 65)).unwrap().admitted());
        assert!(admission.finish(&head.id));
        let decision = admission.retry_next(limited).unwrap();
        assert_eq!(decision.id, next.id);
        assert!(decision.admitted());
        assert_eq!(decision.backfill_count, 1);
        assert_eq!(admission.queue_position(&next_head.id), Some(1));
    }

    #[test]
    fn backfill_respects_fifo_when_disabled_or_the_head_hits_a_global_limit() {
        for (config, blocked, head_reason) in [
            (
                AdmissionConfig {
                    backfill_limit: 0,
                    ..AdmissionConfig::default()
                },
                false,
                Reason::Memory,
            ),
            (
                AdmissionConfig {
                    max_agents: 1,
                    ..AdmissionConfig::default()
                },
                false,
                Reason::MaxAgents,
            ),
            (AdmissionConfig::default(), true, Reason::Pressure),
        ] {
            let mut admission = Admission::new(config);
            admission.set_blocked(blocked);
            admission
                .recover(job("active", Background, Some(1)), Metric::Value(1))
                .unwrap();
            let limited = host(100, 40);
            let head = job("head", Interactive, Some(50));
            assert_eq!(
                admission.submit(head.clone(), limited).unwrap().reason,
                head_reason
            );
            let decision = admission
                .submit(job("small", Background, Some(25)), limited)
                .unwrap();
            assert!(decision.memory.fits());
            assert_eq!(decision.reason, Reason::QueueOrder);
            assert_eq!(decision.backfill_count, 0);
            let decision = admission.retry_next(limited).unwrap();
            assert_eq!(decision.id, head.id);
            assert_eq!(decision.reason, head_reason);
        }
    }

    #[test]
    fn retry_backfills_in_queue_order_and_skips_jobs_already_in_flight() {
        let mut admission = Admission::new(AdmissionConfig::default());
        for (id, priority, bytes) in [
            ("head", Interactive, 50),
            ("restoring", Interactive, 1),
            ("interactive first", Interactive, 2),
            ("interactive second", Interactive, 3),
            ("background", Background, 4),
        ] {
            assert!(!admission
                .submit(job(id, priority, Some(bytes)), host(100, 15))
                .unwrap()
                .admitted());
        }

        let limited = host(100, 40);
        let newcomer = admission
            .submit(job("new", Interactive, Some(5)), limited)
            .unwrap();
        assert_eq!(newcomer.reason, Reason::QueueOrder);
        assert!(admission
            .retry_next_eligible(limited, |id| id.0 != "head")
            .is_none());
        for (index, id) in ["interactive first", "interactive second", "new"]
            .into_iter()
            .enumerate()
        {
            let decision = admission
                .retry_next_eligible(limited, |id| id.0 != "restoring")
                .unwrap();
            assert_eq!(decision.id.0, id);
            assert!(decision.admitted());
            assert_eq!(decision.backfill_count, index + 1);
        }
    }

    #[test]
    fn evicted_jobs_rejoin_fifo_and_must_pass_the_same_formula() {
        let mut admission = Admission::new(AdmissionConfig::default());
        let roomy = host(8000 * MB, 5000 * MB);
        let busy = host(8000 * MB, 2200 * MB);
        let victim = job("victim", Background, None);
        assert!(admission.submit(victim.clone(), roomy).unwrap().admitted());
        assert!(!admission
            .submit(job("waiting", Background, None), busy)
            .unwrap()
            .admitted());
        assert!(admission.evict(victim.clone()));
        assert!(admission.is_evicted(&victim.id));
        assert_eq!(admission.queue_position(&victim.id), Some(2));
        assert_eq!(admission.retry_next(roomy).unwrap().id.0, "waiting");
        let denied = admission.retry_next(busy).unwrap();
        assert_eq!(denied.id, victim.id);
        assert_eq!(denied.reason, Reason::Memory);
        let admitted = admission.retry_next(roomy).unwrap();
        assert!(admitted.admitted());
        assert_eq!(admitted.id, victim.id);
        assert_eq!(admitted.memory.r_new_bytes, denied.memory.r_new_bytes);
        assert!(!admission.is_evicted(&victim.id));
    }

    #[test]
    fn external_work_is_subtracted_and_releasing_it_allows_retry() {
        let mut admission = Admission::new(AdmissionConfig::default());
        let host = host(8_000 * MB, 4_000 * MB);
        admission.set_external_reservation("docker".into(), 2048 * MB);
        let decision = admission.submit(job("a", Interactive, None), host).unwrap();
        assert_eq!(decision.reason, Reason::Memory);
        assert_eq!(
            decision.memory.available_for_new_bytes,
            i128::from(752 * MB)
        );
        assert_eq!(decision.memory.external["docker"], 2048 * MB);
        assert!(admission.release_external("docker"));
        assert!(admission.retry_next(host).unwrap().admitted());
    }

    #[test]
    fn recovered_agents_count_even_with_unavailable_metrics() {
        let config = AdmissionConfig {
            max_agents: 1,
            hard_limit_factor: 1.5,
            ..AdmissionConfig::default()
        };
        let mut admission = Admission::new(config);
        let live = job("live", Background, Some(3));
        admission.set_blocked(true);
        assert!(admission.recover(live.clone(), Metric::Unavailable).is_ok());
        assert_eq!(
            admission.recover(live.clone(), Metric::Unavailable),
            Err(AdmissionError::Duplicate(live.id.clone()))
        );
        let sample = host(8_000 * MB, 4_000 * MB);
        let at_capacity = admission
            .submit(job("new", Interactive, Some(3)), sample)
            .unwrap();
        assert_eq!(at_capacity.memory_max_bytes, 4);
        assert_eq!(at_capacity.reason, Reason::MaxAgents);
        assert!(!at_capacity.memory.running[0].pending_start);
        assert!(!at_capacity.memory.running[0].current_measured);
        assert_eq!(at_capacity.memory.running[0].remaining_bytes, 3);
        assert!(admission.finish(&live.id));
        assert_eq!(
            admission.retry_next(sample).unwrap().reason,
            Reason::Pressure
        );
        admission.set_blocked(false);
        assert!(admission.retry_next(sample).unwrap().admitted());
    }

    #[test]
    fn exact_decimal_headroom_preserves_the_byte_boundary() {
        for (headroom, total, available, fits) in [
            (0.07, 100, 8, true),
            (0.07, 100, 7, false),
            (0.15, 11, 3, true),
            (0.15, 11, 2, false),
            (1.0, u64::MAX, u64::MAX, false),
        ] {
            let admission = Admission::new(AdmissionConfig {
                headroom,
                ..AdmissionConfig::default()
            });
            assert_eq!(
                admission
                    .check_memory(&host(total, available).into(), Some(1))
                    .fits(),
                fits
            );
        }
    }

    #[test]
    fn logs_inputs_and_signed_budget_without_overflow() {
        let mut admission = Admission::new(AdmissionConfig::default());
        let sample = host(u64::MAX, 0);
        admission.set_external_reservation("one".into(), u64::MAX);
        admission.set_external_reservation("two".into(), u64::MAX);
        let decision = admission
            .submit(job("a", Interactive, None), sample)
            .unwrap();
        assert_eq!(decision.reason, Reason::Memory);
        assert_eq!(decision.memory.external_bytes, 2 * u128::from(u64::MAX));
        assert!(decision.memory.available_for_new_bytes < 0);
        let output = serde_json::to_string(&decision).unwrap();
        assert!(output.contains("\"reason\":\"memory\""));
        assert!(output.contains("\"external_bytes\":36893488147419103230"));
    }

    #[test]
    fn explicit_reservation_counts_once_and_claim_adds_nothing() {
        let mut admission = Admission::new(AdmissionConfig::default());
        let roomy = host(16_000 * MB, 12_000 * MB);
        assert!(admission.reserve_explicit("r1".into(), 2500 * MB));
        // A second hold of the same id is refused, never double-counted.
        assert!(!admission.reserve_explicit("r1".into(), 2500 * MB));
        let memory = admission.check_memory(&roomy.into(), Some(10 * MB));
        assert_eq!(memory.sum_bytes, u128::from(2500 * MB));
        assert_eq!(memory.running.len(), 1);
        assert_eq!(memory.running[0].id, ReservationId::Explicit("r1".into()));
        assert_eq!(memory.running[0].u_bytes, 0);
        assert!(memory.running[0].pending_start);

        // The explicit hold really occupies budget (A-1 formula).
        let decision = admission
            .submit(job("agent", Background, Some(9600 * MB)), roomy)
            .unwrap();
        assert_eq!(decision.reason, Reason::Memory);

        // Claim: Reserved -> Starting, same single R_i (A-4).
        assert!(admission.claim_explicit("r1"));
        assert!(!admission.claim_explicit("r1"));
        assert!(!admission.claim_explicit("unknown"));
        let memory = admission.check_memory(&roomy.into(), Some(10 * MB));
        assert_eq!(memory.sum_bytes, u128::from(2500 * MB));
        assert_eq!(memory.running.len(), 1);
        assert_eq!(admission.explicit("r1"), Some((2500 * MB, true)));

        // Activation moves the bytes into ordinary agent accounting once.
        admission
            .activate_explicit("r1", AgentId("r1-agent".into()), Metric::Value(100 * MB))
            .unwrap();
        assert_eq!(admission.explicit("r1"), None);
        assert!(admission
            .activate_explicit("r1", AgentId("again".into()), Metric::Unavailable)
            .is_err());
        let memory = admission.check_memory(&roomy.into(), Some(10 * MB));
        assert_eq!(memory.running.len(), 1);
        assert_eq!(memory.running[0].r_bytes, 2500 * MB);
        assert_eq!(memory.running[0].u_bytes, 100 * MB);
        assert!(admission.finish(&AgentId("r1-agent".into())));
    }

    #[test]
    fn explicit_release_and_huge_bytes_do_not_overflow() {
        let mut admission = Admission::new(AdmissionConfig::default());
        assert!(admission.reserve_explicit("big1".into(), u64::MAX));
        assert!(admission.reserve_explicit("big2".into(), u64::MAX));
        let memory = admission.check_memory(&host(100, 100).into(), Some(1));
        assert!(memory.available_for_new_bytes < 0);
        assert!(!memory.fits());
        assert!(admission.release_explicit("big1"));
        assert!(!admission.release_explicit("big1"));
        assert_eq!(admission.explicit("big2"), Some((u64::MAX, false)));
    }

    #[test]
    fn admission_domains_count_reserved_and_starting_identically() {
        use crate::runtime_model::{
            admission_domains, AdmissionDomain, DomainReservation, NewReservation,
        };
        let domains = vec![AdmissionDomain {
            id: "host".into(),
            parent_id: None,
            available_bytes: 1000,
            headroom_bytes: 100,
        }];
        let new = NewReservation {
            domain_id: "host".into(),
            accounting_node: "/new".into(),
            reserved_bytes: 500,
        };
        for (label, used) in [("reserved", 0), ("starting", 0), ("active-over", 700)] {
            let existing = vec![DomainReservation {
                id: "r1".into(),
                domain_id: "host".into(),
                accounting_node: "/r1".into(),
                reserved_bytes: 400,
                used_bytes: used,
            }];
            let result = admission_domains(&domains, &existing, &new).unwrap();
            match label {
                "active-over" => {
                    // U_i beyond R_i contributes max(0, R_i - U_i) = 0.
                    assert!(result.fits, "{label}");
                    assert_eq!(result.tightest_budget_bytes, 900);
                }
                _ => {
                    // Reserved and Starting both hold R_i with U_i = 0:
                    // 1000 - 100 - 400 = 500, counted once.
                    assert!(result.fits, "{label}");
                    assert_eq!(result.tightest_budget_bytes, 500, "{label}");
                    assert_eq!(result.budgets[0].unused_reserved_bytes, 400, "{label}");
                }
            }
        }
        // One byte more than the single-counted budget does not fit.
        let existing = vec![DomainReservation {
            id: "r1".into(),
            domain_id: "host".into(),
            accounting_node: "/r1".into(),
            reserved_bytes: 400,
            used_bytes: 0,
        }];
        let too_big = NewReservation {
            reserved_bytes: 501,
            ..new
        };
        assert!(
            !admission_domains(&domains, &existing, &too_big)
                .unwrap()
                .fits
        );
    }

    #[test]
    fn capacity_lost_wait_marks_then_restores_tickets() {
        let mut admission = Admission::new(AdmissionConfig::default());
        let tiny = host(100, 100);
        let oversized = job("oversized", Interactive, Some(90));
        // Default headroom 15% of 100 leaves 85 admittable: 90 never fits.
        let decision = admission.submit(oversized.clone(), tiny).unwrap();
        assert_eq!(decision.reason, Reason::ReservationExceedsCapacity);
        assert!(admission.queue_position(&oversized.id).is_some());
        assert!(admission.is_capacity_lost(&oversized.id));
        let lost: Vec<_> = admission.capacity_lost_reservations().collect();
        assert_eq!(lost, [(&oversized.id, 90)]);

        // Capacity returns: the flag clears and the ticket is admitted.
        let roomy = host(1000, 1000);
        let decision = admission.retry_next(roomy).unwrap();
        assert!(decision.admitted());
        assert!(!admission.is_capacity_lost(&oversized.id));
    }

    #[test]
    fn capacity_lost_reject_removes_the_ticket() {
        let config = AdmissionConfig {
            on_capacity_lost: CapacityLostPolicy::Reject,
            ..AdmissionConfig::default()
        };
        let mut admission = Admission::new(config);
        let tiny = host(100, 100);
        let decision = admission
            .submit(job("oversized", Interactive, Some(90)), tiny)
            .unwrap();
        assert_eq!(decision.reason, Reason::ReservationExceedsCapacity);
        assert_eq!(admission.queue_position(&AgentId("oversized".into())), None);
        assert!(!admission.has_queued());
        assert!(!admission.is_capacity_lost(&AgentId("oversized".into())));

        // A feasible ticket behind an oversized one still proceeds, and
        // retry reports the rejected head exactly once.
        let roomy = host(1000, 1000);
        let mut admission = Admission::new(config);
        assert_eq!(
            admission
                .submit(job("big", Interactive, Some(900)), tiny)
                .unwrap()
                .reason,
            Reason::ReservationExceedsCapacity
        );
        let small = job("small", Background, Some(100));
        assert!(admission.submit(small.clone(), roomy).unwrap().admitted());
        assert_eq!(admission.queue_position(&AgentId("big".into())), None);
        assert_eq!(admission.queue_position(&small.id), None);
    }

    #[test]
    fn aging_off_keeps_interactive_first_even_after_long_waits() {
        let mut admission = Admission::new(AdmissionConfig::default());
        assert_eq!(admission.aging_s(), 0);
        let busy = host(100, 15);
        admission
            .submit_at(job("bg", Background, Some(50)), busy, Duration::ZERO)
            .unwrap();
        admission
            .submit_at(
                job("interactive", Interactive, Some(50)),
                busy,
                Duration::from_secs(10),
            )
            .unwrap();
        let roomy = host(1000, 1000);
        let first = admission
            .retry_next_at(roomy, Duration::from_secs(3600))
            .unwrap();
        assert_eq!(first.id.0, "interactive");
        let second = admission
            .retry_next_at(roomy, Duration::from_secs(3600))
            .unwrap();
        assert_eq!(second.id.0, "bg");
    }

    #[test]
    fn aging_promotes_background_waiting_longer_than_the_threshold() {
        let mut admission = Admission::new(AdmissionConfig::default());
        admission.set_aging_s(300);
        let busy = host(100, 15);
        admission
            .submit_at(job("bg", Background, Some(50)), busy, Duration::ZERO)
            .unwrap();
        admission
            .submit_at(
                job("interactive", Interactive, Some(50)),
                busy,
                Duration::from_secs(100),
            )
            .unwrap();
        let roomy = host(1000, 1000);
        // At exactly the threshold the background job has not waited
        // *longer than* aging_s yet: interactive still leads.
        assert_eq!(
            admission.queue_position(&AgentId("bg".into())),
            Some(2),
            "before aging at t=100 (clock only moved by submit)"
        );
        admission.touch(Duration::from_secs(300));
        assert_eq!(admission.queue_position(&AgentId("bg".into())), Some(2));
        // One second past the threshold the aged background job ranks
        // with interactive and wins by its earlier enqueue time.
        admission.touch(Duration::from_secs(301));
        assert_eq!(admission.queue_position(&AgentId("bg".into())), Some(1));
        let first = admission.retry_next(roomy).unwrap();
        assert_eq!(first.id.0, "bg");
        assert!(first.admitted());
        let second = admission.retry_next(roomy).unwrap();
        assert_eq!(second.id.0, "interactive");
    }
}
