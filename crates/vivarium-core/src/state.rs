//! Lifecycle rules and their scheduler consequences.

use crate::AgentState;
use AgentState::*;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SchedulerTreatment {
    pub requires_admission: bool,
    pub has_live_scope: bool,
    pub track_gate_wait: bool,
    pub notify_user: bool,
    pub prefer_eviction: bool,
    pub may_freeze_main: bool,
    pub releases_throttle_on_recovery: bool,
    pub requires_recovery: bool,
    pub preserve_worktree: bool,
}

impl AgentState {
    /// Equal states are legal so repeated observations are idempotent. A transition
    /// from Queued or Evicted to Running must follow a successful admission.
    /// Error can resume an owned run after verification or return to Queued
    /// after cleanup. A stopped agent can be explicitly queued for another run.
    pub fn can_transition_to(self, next: Self) -> bool {
        self == next
            || match self {
                Queued | Evicted => matches!(next, Starting | Running | Error | Done),
                Starting => matches!(next, Queued | Running | Error | Done),
                Running | Gated | WaitingInput | Idle | Throttled => {
                    next.treatment().has_live_scope || matches!(next, Evicted | Error | Done)
                }
                Error => matches!(next, Queued | Running | Throttled | Evicted | Done),
                Done => next == Queued,
            }
    }

    pub fn treatment(self) -> SchedulerTreatment {
        SchedulerTreatment {
            requires_admission: matches!(self, Queued | Evicted),
            has_live_scope: matches!(self, Running | Gated | WaitingInput | Idle | Throttled),
            track_gate_wait: self == Gated,
            notify_user: self == WaitingInput,
            prefer_eviction: matches!(self, Idle | WaitingInput),
            may_freeze_main: matches!(self, Idle | WaitingInput),
            releases_throttle_on_recovery: self == Throttled,
            requires_recovery: matches!(self, Starting | Error),
            preserve_worktree: matches!(self, Evicted | Done),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_admission_can_restart_evicted_or_queued_work() {
        for pending in [Queued, Evicted] {
            assert!(pending.treatment().requires_admission);
            assert!(pending.can_transition_to(Running));
            assert!(pending.can_transition_to(Done));
            for other in [Gated, Idle, WaitingInput, Throttled] {
                assert!(!pending.can_transition_to(other));
            }
        }
    }

    #[test]
    fn live_observations_can_change_and_eviction_returns_to_admission() {
        let live = [Running, Idle, WaitingInput, Gated, Throttled];
        for state in live {
            assert!(state.treatment().has_live_scope);
            for next in live {
                assert!(state.can_transition_to(next));
            }
            assert!(state.can_transition_to(Evicted));
            assert!(state.can_transition_to(Error));
            assert!(state.can_transition_to(Done));
            assert!(!state.can_transition_to(Queued));
        }
    }

    #[test]
    fn scheduler_treatment_covers_gate_input_throttle_and_completion() {
        assert!(Gated.treatment().track_gate_wait);
        assert!(WaitingInput.treatment().notify_user);
        assert!(Idle.treatment().prefer_eviction);
        assert!(Throttled.treatment().releases_throttle_on_recovery);
        assert!(!Running.treatment().may_freeze_main);
        assert!(Error.treatment().requires_recovery);
        assert!(Error.can_transition_to(Queued));
        assert!(Error.can_transition_to(Running));
        assert!(Error.can_transition_to(Throttled));
        assert!(Error.can_transition_to(Evicted));
        assert!(Done.can_transition_to(Queued));
        assert!(!Done.can_transition_to(Running));
        assert!(Done.treatment().preserve_worktree);
    }
}
