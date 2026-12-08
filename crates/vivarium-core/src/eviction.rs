//! Select eviction victims from ownership-verified live agents.

use crate::{AgentId, AgentState, Metric, Priority};
use std::cmp::Reverse;

#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub id: AgentId,
    pub priority: Priority,
    pub state: AgentState,
    pub memory_current: Metric<u64>,
}

pub fn pick_victim(candidates: &[Candidate]) -> Option<&Candidate> {
    candidates
        .iter()
        .filter(|candidate| candidate.state.treatment().has_live_scope)
        .min_by_key(|candidate| {
            let class = match candidate.priority {
                Priority::Background if candidate.state.treatment().prefer_eviction => 0,
                Priority::Background => 1,
                Priority::Interactive => 2,
            };
            let memory = match candidate.memory_current {
                Metric::Value(bytes) => Some(bytes),
                Metric::Unavailable => None,
            };
            (
                class,
                Reverse(memory),
                candidate.state == AgentState::Running,
                &candidate.id,
            )
        })
}

/// CPU enforcement targets only the child workloads of live background agents.
/// The state table's optional idle-main freeze is unnecessary for this policy.
pub fn can_freeze_children(priority: Priority, state: AgentState) -> bool {
    priority == Priority::Background && state.treatment().has_live_scope
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(id: &str, priority: Priority, state: AgentState, bytes: u64) -> Candidate {
        Candidate {
            id: AgentId(id.into()),
            priority,
            state,
            memory_current: Metric::Value(bytes),
        }
    }

    #[test]
    fn idle_and_waiting_background_then_largest_background_then_interactive() {
        use AgentState::*;
        use Priority::*;
        let candidates = [
            candidate("interactive", Interactive, Idle, 1000),
            candidate("largest", Background, Running, 400),
            candidate("gated", Background, Gated, 200),
            candidate("idle", Background, Idle, 100),
            candidate("waiting", Background, WaitingInput, 150),
        ];
        assert_eq!(pick_victim(&candidates).unwrap().id.0, "waiting");
        assert_eq!(pick_victim(&candidates[..4]).unwrap().id.0, "idle");
        assert_eq!(pick_victim(&candidates[..3]).unwrap().id.0, "largest");
        assert_eq!(pick_victim(&candidates[..1]).unwrap().id.0, "interactive");
    }

    #[test]
    fn inactive_candidates_are_never_chosen_and_ties_are_stable() {
        use AgentState::*;
        use Priority::Background;
        let candidates = [
            candidate("queued", Background, Queued, 1_000),
            candidate("done", Background, Done, 2_000),
            candidate("z", Background, Idle, 0),
            candidate("a", Background, Idle, 0),
            Candidate {
                memory_current: Metric::Unavailable,
                ..candidate("unknown", Background, Idle, 0)
            },
        ];
        assert!(pick_victim(&candidates[..2]).is_none());
        assert_eq!(pick_victim(&candidates).unwrap().id.0, "a");
    }

    #[test]
    fn running_background_allows_child_freeze_but_forbids_main_freeze() {
        assert!(can_freeze_children(
            Priority::Background,
            AgentState::Running
        ));
        assert!(!AgentState::Running.treatment().may_freeze_main);
        assert!(!can_freeze_children(
            Priority::Interactive,
            AgentState::Running
        ));
        assert!(!can_freeze_children(
            Priority::Background,
            AgentState::Evicted
        ));
    }
}
