//! Build tokens and retryable timeouts using the same memory ledger as agents.

use crate::{
    admission::{Admission, AdmissionSample, MemoryDecision},
    config::BuildGateConfig,
    history::{normalize_command, normalize_path},
    Metric,
};
use serde::{Deserialize, Serialize};
use std::{collections::VecDeque, path::PathBuf, time::Duration};

pub const EX_TEMPFAIL: i32 = 75;

/// Identity of a build cgroup created by the owning platform.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildCgroup {
    pub path: PathBuf,
    pub inode: u64,
    pub parent_inode: u64,
}

#[derive(Debug, Default)]
pub struct BuildUsage {
    pub populated: bool,
    pub memory_current: Option<u64>,
    pub memory_peak: Option<u64>,
    pub cpu_usage_usec: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct GateKey {
    pub argv: Vec<String>,
    pub worktree: PathBuf,
}

impl GateKey {
    /// Use a canonical worktree path and the command's actual argv.
    pub fn new(argv: &[String], worktree: impl Into<PathBuf>) -> Self {
        Self {
            argv: normalize_command(argv),
            worktree: normalize_path(&worktree.into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum WaitReason {
    QueueOrder,
    Pressure,
    Tokens,
    Memory(Box<MemoryDecision>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateTimeout {
    pub position: usize,
    pub exit_code: i32,
    pub stderr: String,
}

impl GateTimeout {
    fn new(position: usize) -> Self {
        Self {
            position,
            exit_code: EX_TEMPFAIL,
            stderr: format!(
                "vivarium: timed out waiting for memory. Run the same command again to keep your place in line (currently #{position})."
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum GateDecision {
    Granted(Box<MemoryDecision>),
    Waiting { position: usize, reason: WaitReason },
    TimedOut(GateTimeout),
    AlreadyRunning,
    NotWaiting,
}

#[derive(Debug)]
struct Ticket {
    key: GateKey,
    expected_peak_bytes: Option<u64>,
    /// None for a disconnected waiter retaining its place.
    attempt: Option<Attempt>,
}

#[derive(Debug)]
struct Attempt {
    started: Duration,
    max_wait: Duration,
}

impl Ticket {
    fn waiting_at(&self, now: Duration) -> bool {
        self.attempt
            .as_ref()
            .is_some_and(|attempt| now.saturating_sub(attempt.started) < attempt.max_wait)
    }
}

/// Use one gate with one admission ledger. Granting a token reserves the build's
/// expected memory before the method returns.
#[derive(Debug)]
pub struct BuildGate {
    tickets: VecDeque<Ticket>,
    base_tokens: usize,
    token_limit: usize,
    max_wait: Duration,
}

impl BuildGate {
    pub fn new(config: &BuildGateConfig, cores: usize) -> Self {
        let tokens = config.tokens.resolve(cores);
        Self {
            tickets: VecDeque::new(),
            base_tokens: tokens,
            token_limit: tokens,
            max_wait: Duration::from_secs(config.max_wait_s),
        }
    }

    /// Lowering the limit affects new grants and preserves already-held tokens.
    pub fn set_token_limit(&mut self, limit: usize) {
        self.token_limit = limit.min(self.base_tokens);
    }

    pub fn request(
        &mut self,
        admission: &mut Admission,
        key: GateKey,
        expected_peak_bytes: Option<u64>,
        sample: impl Into<AdmissionSample>,
        now: Duration,
    ) -> GateDecision {
        self.request_with_timeout(
            admission,
            key,
            expected_peak_bytes,
            sample,
            now,
            self.max_wait,
        )
    }

    /// A repo can supply its wait period for this attempt. Repeated requests
    /// during an active attempt preserve its original deadline.
    pub fn request_with_timeout(
        &mut self,
        admission: &mut Admission,
        key: GateKey,
        expected_peak_bytes: Option<u64>,
        sample: impl Into<AdmissionSample>,
        now: Duration,
        max_wait: Duration,
    ) -> GateDecision {
        if admission.build_active(&key) {
            return GateDecision::AlreadyRunning;
        }
        if let Some(ticket) = self.tickets.iter_mut().find(|ticket| ticket.key == key) {
            if !ticket.waiting_at(now) {
                ticket.attempt = Some(Attempt {
                    started: now,
                    max_wait,
                });
                ticket.expected_peak_bytes = expected_peak_bytes;
            }
        } else {
            self.tickets.push_back(Ticket {
                key: key.clone(),
                expected_peak_bytes,
                attempt: Some(Attempt {
                    started: now,
                    max_wait,
                }),
            });
        }

        // A zero-duration attempt is allowed a single immediate check.
        let position = self.queue_position(&key).expect("request has a ticket");
        let decision = self.try_grant(admission, &sample.into(), now, position);
        if max_wait.is_zero()
            && matches!(decision, GateDecision::Waiting { .. })
            && !self.tickets[position - 1].waiting_at(now)
        {
            return GateDecision::TimedOut(GateTimeout::new(position));
        }
        decision
    }

    pub fn poll(
        &mut self,
        admission: &mut Admission,
        key: &GateKey,
        sample: impl Into<AdmissionSample>,
        now: Duration,
    ) -> GateDecision {
        if admission.build_active(key) {
            return GateDecision::AlreadyRunning;
        }
        let Some(position) = self.queue_position(key) else {
            return GateDecision::NotWaiting;
        };
        let ticket = &self.tickets[position - 1];
        if ticket.attempt.is_none() {
            return GateDecision::NotWaiting;
        }
        if !ticket.waiting_at(now) {
            return GateDecision::TimedOut(GateTimeout::new(position));
        }
        self.try_grant(admission, &sample.into(), now, position)
    }

    /// Report the retained position, including dormant tickets. Only live
    /// waiters occupy a scheduling slot, so an abandoned retry cannot stall the gate.
    pub fn queue_position(&self, key: &GateKey) -> Option<usize> {
        self.tickets
            .iter()
            .position(|ticket| ticket.key == *key)
            .map(|index| index + 1)
    }

    /// A disconnected client may rejoin at the same position on its next attempt.
    pub fn park(&mut self, key: &GateKey) -> bool {
        let Some(position) = self.queue_position(key) else {
            return false;
        };
        self.tickets[position - 1].attempt = None;
        true
    }

    pub fn cancel(&mut self, key: &GateKey) -> bool {
        let Some(position) = self.queue_position(key) else {
            return false;
        };
        self.tickets.remove(position - 1);
        true
    }

    pub fn release(&mut self, admission: &mut Admission, key: &GateKey) -> bool {
        admission.release_build(key)
    }

    /// Restore a previously granted token before considering new requests.
    pub fn recover(&mut self, admission: &mut Admission, key: GateKey, estimate: u64) {
        admission.recover_build(key, estimate);
    }

    pub fn set_estimate(&mut self, admission: &mut Admission, key: &GateKey, estimate: u64) {
        admission.set_build_estimate(key, estimate);
    }

    /// Supply memory attributed to the build only when it can be measured
    /// separately from the parent agent's contribution to the ledger.
    pub fn update_usage(
        &mut self,
        admission: &mut Admission,
        key: &GateKey,
        usage: Metric<u64>,
    ) -> bool {
        admission.update_build_usage(key, usage)
    }

    fn try_grant(
        &mut self,
        admission: &mut Admission,
        sample: &AdmissionSample,
        now: Duration,
        position: usize,
    ) -> GateDecision {
        let index = position - 1;
        let reason = if admission.is_blocked() {
            WaitReason::Pressure
        } else if self
            .tickets
            .iter()
            .take(index)
            .any(|ticket| ticket.waiting_at(now))
        {
            WaitReason::QueueOrder
        } else if admission.active_builds() >= self.token_limit {
            WaitReason::Tokens
        } else {
            let memory = admission.check_memory(sample, self.tickets[index].expected_peak_bytes);
            if memory.fits() {
                let ticket = self.tickets.remove(index).expect("grant requires a ticket");
                admission.reserve_build(ticket.key, &memory);
                return GateDecision::Granted(Box::new(memory));
            }
            WaitReason::Memory(Box::new(memory))
        };
        GateDecision::Waiting { position, reason }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        admission::Job,
        config::{AdmissionConfig, Tokens, MB},
        AgentId, HostMemory, Priority,
    };

    fn key(command: &str, worktree: &str) -> GateKey {
        let args: Vec<_> = command.split_whitespace().map(str::to_owned).collect();
        GateKey::new(&args, worktree)
    }

    fn host(available: u64) -> HostMemory {
        HostMemory {
            total: 8000 * MB,
            available: available * MB,
            swap_total: 0,
            swap_free: 0,
        }
    }

    fn setup(tokens: usize) -> (Admission, BuildGate) {
        let config = BuildGateConfig {
            tokens: Tokens::Fixed(tokens),
            ..BuildGateConfig::default()
        };
        (
            Admission::new(AdmissionConfig::default()),
            BuildGate::new(&config, 4),
        )
    }

    fn s(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    #[test]
    fn tokens_and_memory_both_required() {
        let (mut admission, mut gate) = setup(1);
        let a = key("cargo check", "/a");
        let b = key("cargo build", "/a");
        assert!(matches!(
            gate.request(&mut admission, a.clone(), None, host(2000), s(0)),
            GateDecision::Waiting {
                position: 1,
                reason: WaitReason::Memory(_)
            }
        ));
        assert!(matches!(
            gate.poll(&mut admission, &a, host(4500), s(1)),
            GateDecision::Granted(_)
        ));
        assert_eq!(
            gate.request(&mut admission, a.clone(), None, host(4500), s(1)),
            GateDecision::AlreadyRunning
        );
        assert_eq!(
            gate.request(&mut admission, b.clone(), None, host(4500), s(2)),
            GateDecision::Waiting {
                position: 1,
                reason: WaitReason::Tokens
            }
        );
        assert!(gate.release(&mut admission, &a));
        assert!(matches!(
            gate.poll(&mut admission, &b, host(4500), s(3)),
            GateDecision::Granted(_)
        ));
    }

    #[test]
    fn builds_and_agents_share_reservations_in_both_directions() {
        let (mut admission, mut gate) = setup(4);
        let sample = host(4200);
        let agent = Job {
            id: AgentId("a".into()),
            priority: Priority::Interactive,
            expected_peak_bytes: None,
        };
        assert!(admission.submit(agent, sample).unwrap().admitted());
        let a = key("cargo build", "/a");
        let b = key("npm install", "/b");
        let GateDecision::Granted(memory) = gate.request(&mut admission, a, None, sample, s(0))
        else {
            panic!("A and the build fit exactly");
        };
        assert_eq!(memory.sum_bytes, 1500 * MB as u128);
        assert!(matches!(
            gate.request(&mut admission, b, None, sample, s(0)),
            GateDecision::Waiting {
                reason: WaitReason::Memory(_),
                ..
            }
        ));
        let agent = Job {
            id: AgentId("b".into()),
            priority: Priority::Interactive,
            expected_peak_bytes: None,
        };
        let decision = admission.submit(agent, sample).unwrap();
        assert!(!decision.admitted());
        assert_eq!(decision.memory.sum_bytes, 3000 * MB as u128);
    }

    #[test]
    fn pressure_is_applied_to_new_grants_even_when_tokens_and_memory_are_free() {
        let (mut admission, mut gate) = setup(2);
        let a = key("cargo build", "/a");
        admission.set_blocked(true);
        assert_eq!(
            gate.request(&mut admission, a.clone(), None, host(7000), s(0)),
            GateDecision::Waiting {
                position: 1,
                reason: WaitReason::Pressure
            }
        );
        admission.set_blocked(false);
        gate.set_token_limit(0);
        assert_eq!(
            gate.poll(&mut admission, &a, host(7000), s(2)),
            GateDecision::Waiting {
                position: 1,
                reason: WaitReason::Tokens
            }
        );
        gate.set_token_limit(1);
        assert!(matches!(
            gate.poll(&mut admission, &a, host(7000), s(3)),
            GateDecision::Granted(_)
        ));
    }

    #[test]
    fn timeout_returns_75_and_never_grants_even_if_memory_recovers() {
        let (mut admission, mut gate) = setup(1);
        for repo in ["/a", "/b", "/c"] {
            let _ = gate.request(
                &mut admission,
                key("cargo check", repo),
                None,
                host(1000),
                s(0),
            );
        }
        let c = key("cargo check", "/c");
        assert_eq!(gate.poll(&mut admission, &c, host(7000), s(90)),
            GateDecision::TimedOut(GateTimeout {
                position: 3,
                exit_code: 75,
                stderr: "vivarium: timed out waiting for memory. Run the same command again to keep your place in line (currently #3).".into(),
            }));
        assert_eq!(gate.queue_position(&c), Some(3));
        assert!(!gate.release(&mut admission, &c));
        let a = key("cargo check", "/a");
        assert!(matches!(
            gate.request(&mut admission, a.clone(), None, host(1000), s(91)),
            GateDecision::Waiting { position: 1, .. }
        ));
        assert_eq!(
            gate.request(&mut admission, c.clone(), None, host(7000), s(92)),
            GateDecision::Waiting {
                position: 3,
                reason: WaitReason::QueueOrder
            }
        );
        assert!(matches!(
            gate.poll(&mut admission, &a, host(7000), s(92)),
            GateDecision::Granted(_)
        ));
        assert!(gate.release(&mut admission, &a));
        assert!(matches!(
            gate.poll(&mut admission, &c, host(7000), s(93)),
            GateDecision::Granted(_)
        ));
    }

    #[test]
    fn expired_and_parked_tickets_keep_priority_without_blocking_live_waiters() {
        let (mut admission, mut gate) = setup(1);
        let a = key("cargo check", "/a");
        let b = key("cargo check", "/b");
        gate.request_with_timeout(&mut admission, a.clone(), None, host(1000), s(0), s(3));
        assert!(matches!(
            gate.request(&mut admission, b.clone(), None, host(7000), s(3)),
            GateDecision::Granted(_)
        ));
        assert!(gate.release(&mut admission, &b));
        assert!(gate.park(&a));
        assert_eq!(
            gate.poll(&mut admission, &a, host(7000), s(4)),
            GateDecision::NotWaiting
        );
        assert_eq!(gate.queue_position(&a), Some(1));
        assert!(gate.cancel(&a));
        assert_eq!(gate.queue_position(&a), None);
    }

    #[test]
    fn duplicate_waiter_preserves_original_timeout_and_override() {
        let (mut admission, mut gate) = setup(1);
        let a = key("cargo check", "/a");
        gate.request_with_timeout(&mut admission, a.clone(), None, host(1000), s(0), s(3));
        gate.request(&mut admission, a.clone(), None, host(1000), s(2));
        assert!(matches!(
            gate.poll(&mut admission, &a, host(7000), s(3)),
            GateDecision::TimedOut(_)
        ));
        assert!(matches!(
            gate.request_with_timeout(&mut admission, a, None, host(7000), s(4), s(0)),
            GateDecision::Granted(_)
        ));
    }
}
