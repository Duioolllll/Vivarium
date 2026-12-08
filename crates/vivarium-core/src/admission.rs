//! The shared memory ledger for agent and build admission.

use crate::{
    config::{AdmissionConfig, MB},
    gate::GateKey,
    queue::Queue,
    AgentId, HostMemory, Metric, Priority,
};
use serde::Serialize;
use std::collections::BTreeMap;

impl AdmissionConfig {
    /// The requested memory.max, in bytes. The kernel can round it down to a page boundary.
    pub fn memory_max_bytes(self, expected_peak_bytes: u64) -> u64 {
        scale_bytes(expected_peak_bytes, self.hard_limit_factor).0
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
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReservationId {
    Agent(AgentId),
    Build(GateKey),
    LingeringBuild(String),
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
    pub total_bytes: u64,
    pub a_bytes: u64,
    pub headroom: f64,
    pub h_bytes: f64,
    pub running: Vec<Usage>,
    pub sum_bytes: u128,
    pub external: BTreeMap<String, u64>,
    pub external_bytes: u128,
    pub r_new_bytes: u64,
    /// Whole-byte floor of the signed admission budget, including external reservations.
    pub available_for_new_bytes: i128,
}

impl MemoryDecision {
    pub fn fits(&self) -> bool {
        self.available_for_new_bytes >= i128::from(self.r_new_bytes)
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
}

#[derive(Debug)]
struct Pending {
    job: Job,
    evicted: bool,
}

#[derive(Debug)]
struct Reservation {
    expected_peak: u64,
    /// None for a reservation awaiting launch, Unavailable for a missing sample.
    usage: Option<Metric<u64>>,
    job: Option<Job>,
}

/// Keep a single instance in the daemon. All checks and reservation changes
/// require an exclusive borrow, including gate joins via the same memory ledger.
/// Supply a fresh host snapshot and matching usage samples before each decision.
#[derive(Debug)]
pub struct Admission {
    config: AdmissionConfig,
    queue: Queue<Pending>,
    agents: BTreeMap<AgentId, Reservation>,
    builds: BTreeMap<GateKey, Reservation>,
    lingering_builds: BTreeMap<String, Reservation>,
    external: BTreeMap<String, u64>,
    blocked: bool,
}

impl Admission {
    pub fn new(config: AdmissionConfig) -> Self {
        Self {
            config,
            queue: Queue::default(),
            agents: BTreeMap::new(),
            builds: BTreeMap::new(),
            lingering_builds: BTreeMap::new(),
            external: BTreeMap::new(),
            blocked: false,
        }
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
                job: None,
            },
        );
    }

    pub fn release_lingering_build(&mut self, id: &str) {
        self.lingering_builds.remove(id);
    }

    pub fn submit(&mut self, job: Job, host: HostMemory) -> Result<Decision, AdmissionError> {
        self.ensure_new(&job.id)?;
        let id = job.id.clone();
        self.queue.push(
            job.priority,
            Pending {
                job,
                evicted: false,
            },
        );
        Ok(self.decide(&id, host))
    }

    pub fn retry_next(&mut self, host: HostMemory) -> Option<Decision> {
        let id = self.queue.peek()?.job.id.clone();
        Some(self.decide(&id, host))
    }

    pub fn queue_position(&self, id: &AgentId) -> Option<usize> {
        self.queue.position(|pending| pending.job.id == *id)
    }

    pub fn is_evicted(&self, id: &AgentId) -> bool {
        self.queue
            .iter()
            .any(|pending| pending.evicted && pending.job.id == *id)
    }

    pub fn cancel(&mut self, id: &AgentId) -> bool {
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
                job: Some(job),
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
    pub fn evict(&mut self, id: &AgentId) -> bool {
        let Some(reservation) = self.agents.remove(id) else {
            return false;
        };
        let job = reservation.job.expect("agent reservations have a job");
        self.queue
            .push(job.priority, Pending { job, evicted: true });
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
                job: None,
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

    pub(crate) fn check_memory(
        &self,
        host: HostMemory,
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
        let h_bytes = self.config.headroom * host.total as f64;
        let (whole_headroom, fractional) = scale_bytes(host.total, self.config.headroom);

        // A - H - sum(max(0, R_i - U_i)), with the external reservations
        // subtracted separately. The fractional part of H rounds the resulting
        // budget down, preserving the exact comparison to integer R_new.
        let available_for_new_bytes = i128::from(host.available)
            - whole_headroom as i128
            - i128::from(fractional)
            - sum_bytes as i128
            - external_bytes as i128;

        MemoryDecision {
            total_bytes: host.total,
            a_bytes: host.available,
            headroom: self.config.headroom,
            h_bytes,
            running,
            sum_bytes,
            external: self.external.clone(),
            external_bytes,
            r_new_bytes: self.estimate(expected_peak),
            available_for_new_bytes,
        }
    }

    fn decide(&mut self, id: &AgentId, host: HostMemory) -> Decision {
        let (index, pending) = self
            .queue
            .iter()
            .enumerate()
            .find(|(_, pending)| pending.job.id == *id)
            .expect("the job has a queue ticket");
        let queue_position = index + 1;
        let memory = self.check_memory(host, pending.job.expected_peak_bytes);
        let memory_max_bytes = self.config.memory_max_bytes(memory.r_new_bytes);
        let active_agents = self.agents.len();
        let reason = if queue_position != 1 {
            Reason::QueueOrder
        } else if active_agents >= self.config.max_agents {
            Reason::MaxAgents
        } else if self.blocked {
            Reason::Pressure
        } else if !memory.fits() {
            Reason::Memory
        } else {
            Reason::Admitted
        };
        let decision = Decision {
            id: id.clone(),
            priority: pending.job.priority,
            memory,
            memory_max_bytes,
            active_agents,
            max_agents: self.config.max_agents,
            queue_position,
            blocked: self.blocked,
            reason,
        };
        if decision.admitted() {
            let job = self
                .queue
                .pop()
                .expect("the admitted job is at the front")
                .job;
            self.agents.insert(
                id.clone(),
                Reservation {
                    expected_peak: decision.memory.r_new_bytes,
                    usage: None,
                    job: Some(job),
                },
            );
        }
        decision
    }

    fn ensure_new(&self, id: &AgentId) -> Result<(), AdmissionError> {
        if self.agents.contains_key(id) || self.queue_position(id).is_some() {
            return Err(AdmissionError::Duplicate(id.clone()));
        }
        Ok(())
    }

    fn estimate(&self, expected_peak: Option<u64>) -> u64 {
        expected_peak.unwrap_or_else(|| self.config.default_estimate_mb.saturating_mul(MB))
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
        assert!(admission.evict(&victim.id));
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
                    .check_memory(host(total, available), Some(1))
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
}
