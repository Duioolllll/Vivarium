use std::hash::{DefaultHasher, Hash, Hasher};

use super::*;

const PANE_INTERVAL: Duration = Duration::from_secs(2);
const IDLE_INTERVAL: Duration = Duration::from_secs(30);

pub(super) struct Observation {
    sample_at: Instant,
    changed_at: Instant,
    pane_hash: Option<u64>,
    hook: Option<Instant>,
}

impl<B: Backend> Engine<B> {
    pub(super) fn trust_hook(&mut self, id: &AgentId) {
        let now = Instant::now();
        let observation = self
            .observations
            .entry(id.clone())
            .or_insert_with(|| Observation {
                changed_at: now,
                sample_at: now,
                pane_hash: None,
                hook: None,
            });
        observation.hook = Some(now);
    }

    pub(super) fn detect(&mut self, agent: &mut Agent) -> Result<()> {
        if !matches!(
            agent.state,
            AgentState::Running | AgentState::WaitingInput | AgentState::Idle
        ) {
            return Ok(());
        }
        let now = Instant::now();
        if self
            .observations
            .get(&agent.id)
            .is_some_and(|o| now.duration_since(o.sample_at) < PANE_INTERVAL)
        {
            return Ok(());
        }
        let record = agent.ownership.as_ref().context("no run record")?;
        let pane = self.backend.capture_pane(record).ok();
        let cpu = self
            .metrics
            .get(&agent.id)
            .map_or(Metric::Unavailable, |m| m.cpu_percent);
        let observation = self
            .observations
            .entry(agent.id.clone())
            .or_insert_with(|| Observation {
                changed_at: now,
                sample_at: now,
                pane_hash: None,
                hook: None,
            });
        observation.sample_at = now;
        let working = matches!(cpu, Metric::Value(percent) if percent >= 2.0);
        let pane_has_input = pane.as_ref().is_some_and(|text| {
            text.lines()
                .rev()
                .filter(|line| !line.trim().is_empty())
                .take(8)
                .any(|line| {
                    line.contains("Would you like to run the following command?")
                        || line.contains("Approval required")
                        || line.contains("Allow this command?")
                })
        });
        let pane_hash = pane.as_ref().map(|text| {
            let mut hash = DefaultHasher::new();
            text.trim_end().hash(&mut hash);
            hash.finish()
        });
        let changed = pane_hash.is_some()
            && observation.pane_hash.is_some()
            && pane_hash != observation.pane_hash;
        if pane_hash.is_some() {
            observation.pane_hash = pane_hash;
        }

        // Explicit hook states win until there is fresh pane or sustained CPU activity.
        if observation
            .hook
            .is_some_and(|hook| now.duration_since(hook) < PANE_INTERVAL * 2)
            || (observation.hook.is_some() && !changed && !working)
        {
            return Ok(());
        }
        observation.hook = None;
        if changed || working {
            observation.changed_at = now;
        }
        let (state, reason) = if pane_has_input {
            (AgentState::WaitingInput, "pane_approval")
        } else if changed || working {
            (AgentState::Running, "agent_activity")
        } else if (pane.is_some() || matches!(cpu, Metric::Value(_)))
            && now.duration_since(observation.changed_at) >= IDLE_INTERVAL
        {
            (AgentState::Idle, "agent_inactive")
        } else {
            return Ok(());
        };
        if agent.state != state {
            self.change(agent.clone(), state, reason, None)?;
            agent.state = state;
        }
        Ok(())
    }
}
