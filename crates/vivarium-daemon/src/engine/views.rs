//! `AgentView` projection for `ls`/`top`.

use vivarium_core::config::MB;
use vivarium_core::Metric;

use super::{AgentView, Backend, Engine, SAMPLE_INTERVAL};
use crate::store::Agent;

pub(super) fn mb(metric: Metric<u64>) -> Metric<u64> {
    match metric {
        Metric::Value(n) => Metric::Value(n / MB),
        Metric::Unavailable => Metric::Unavailable,
    }
}

impl<B: Backend> Engine<B> {
    pub(super) fn view(&self, agent: &Agent) -> AgentView {
        let (lingering_build_count, lingering_build_memory_mb) = self.lingering_builds(&agent.id);
        let sample = self
            .metrics
            .get(&agent.id)
            .filter(|metrics| metrics.at.elapsed() <= SAMPLE_INTERVAL * 2);
        AgentView {
            id: agent.id.clone(),
            agent: agent.provider.clone(),
            state: agent.state,
            priority: agent.priority,
            memory_reserve_bytes: agent.estimate,
            memory_max_bytes: agent.memory_max,
            cpu_weight: agent.cpu_weight,
            cpu_max: agent.cpu_max,
            resource_sources: agent.resource_sources,
            memory_mb: sample.map_or(Metric::Unavailable, |m| {
                Metric::Value(m.sample.memory_current / MB)
            }),
            memory_peak_mb: sample.map_or(Metric::Unavailable, |m| mb(m.sample.memory_peak)),
            cpu_percent: sample.map_or(Metric::Unavailable, |m| m.cpu_percent),
            processes: sample.map_or(Metric::Unavailable, |m| m.sample.pids),
            pressure: self.pressure_label.clone(),
            outcome: agent.outcome,
            reason: agent.reason.clone(),
            lingering_build_count,
            lingering_build_memory_mb,
            gate_position: self
                .tickets
                .values()
                .filter(|ticket| ticket.agent.as_ref() == Some(&agent.id))
                .filter_map(|ticket| ticket.position)
                .min(),
        }
    }
}
