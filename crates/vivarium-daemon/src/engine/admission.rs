//! Admission estimates + queue decisions for `run` (ARCH \u00a74, A-6).

use std::path::Path;

use anyhow::{bail, Result};
use vivarium_core::admission::{
    AdmissionSample, AvailableMemory, Decision, Job, MemoryDecision, Reason,
};
use vivarium_core::config::{
    AdmissionConfig, AgentConfig, Config, ResourceSource, ResourceSources,
};
use vivarium_core::history::{active_bound, quantile, BinaryIdentity, CommandSignature};
use vivarium_core::{AgentId, AgentState, Event, MIB};

use super::{timestamp, Backend, Engine, Run};
use crate::integration::binary_identity;
use crate::rpc::RpcError;
use crate::store::Agent;

pub(super) fn job(agent: &Agent, delegated_memory: bool) -> Job {
    Job {
        id: agent.id.clone(),
        priority: agent.priority,
        expected_peak_bytes: Some(agent_reserve(agent, delegated_memory)),
    }
}

pub(super) fn agent_reserve(agent: &Agent, delegated_memory: bool) -> u64 {
    admission_reserve(
        agent.uncapped_estimate.unwrap_or(agent.estimate),
        agent.memory_max,
        agent.resource_sources,
        cap_is_enforceable(agent, delegated_memory),
    )
}

pub(super) fn cap_is_enforceable(agent: &Agent, delegated_memory: bool) -> bool {
    if agent.ownership.is_some() {
        // A fallback process can still have a cgroup path. Older rows with
        // no launch receipt cannot establish that the hard cap was applied.
        agent.launch.as_ref().is_some_and(|launch| launch.scoped)
    } else {
        delegated_memory
    }
}

pub(super) fn automatic_reserve(sources: ResourceSources) -> bool {
    matches!(
        sources.memory_reserve,
        ResourceSource::Auto | ResourceSource::History | ResourceSource::Default
    )
}

pub(super) fn manual_memory_max(sources: ResourceSources) -> bool {
    matches!(
        sources.memory_max,
        ResourceSource::Cli | ResourceSource::Repo | ResourceSource::Global
    )
}

pub(super) fn admission_reserve(
    estimate: u64,
    memory_max: u64,
    sources: ResourceSources,
    delegated_memory: bool,
) -> u64 {
    if delegated_memory && automatic_reserve(sources) && manual_memory_max(sources) {
        estimate.min(memory_max)
    } else {
        estimate
    }
}

/// History-quantile estimator shared by run/exec/spawn (D96).
pub(super) fn estimate_from_store(
    store: &crate::store::Store,
    signature: &CommandSignature,
    config: AdmissionConfig,
) -> Result<u64> {
    let peaks: Vec<_> = store
        .samples(&signature_string(signature)?)?
        .into_iter()
        .map(|sample| sample.peak_bytes)
        .collect();
    Ok(config.estimate_bytes(quantile(&peaks, config.estimate_quantile)))
}

pub(super) fn signature_string(signature: &CommandSignature) -> Result<String> {
    Ok(serde_json::to_string(&(&signature.repo, &signature.argv))?)
}

pub(super) fn agent_signatures(
    repo: &Path,
    agent: &str,
    provider: &AgentConfig,
) -> Result<(String, String)> {
    // Generated hook arguments contain a session ID. Only the configured argv
    // identifies a command for history.
    let command = CommandSignature::new(repo, std::slice::from_ref(&provider.cmd));
    let signature = serde_json::to_string(&(&command.repo, agent, &command.argv))?;
    Ok((signature, signature_string(&command)?))
}

pub(super) fn prefer_cli<T>(
    cli: Option<T>,
    config: Option<T>,
    source: &mut ResourceSource,
) -> Option<T> {
    if cli.is_some() {
        *source = ResourceSource::Cli;
        cli
    } else {
        config
    }
}

pub(super) fn cpu_quota(cores: f64, available: usize) -> Result<(u64, u64)> {
    anyhow::ensure!(
        cores.is_finite() && cores > 0.0,
        "CPU max must be greater than zero"
    );
    anyhow::ensure!(
        cores <= available as f64,
        "CPU max exceeds the {available} available CPU cores"
    );
    // Linux requires both quota and period to be at least 1 ms and
    // the period to be at most 1 s. Use a slower period for small quotas.
    let period = (1000.0 / cores).ceil().max(100_000.0);
    anyhow::ensure!(
        period <= 1_000_000.0,
        "CPU max is below the cgroup minimum of 0.001 cores"
    );
    Ok(((cores * period).floor().max(1000.0) as u64, period as u64))
}

/// Per-agent hard limits requested from provider config (D3):
/// applied to exec/DaemonSpawn scopes like the `run` path applies
/// them via `Limits`. `None` fields are not requested.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct RequestedLimits {
    pub memory_max_bytes: Option<u64>,
    pub cpu_max: Option<(u64, u64)>,
    pub cpu_weight: Option<u32>,
}

impl RequestedLimits {
    pub(super) fn any(&self) -> bool {
        self.memory_max_bytes.is_some() || self.cpu_max.is_some() || self.cpu_weight.is_some()
    }
    /// Fail-closed validation shared by exec/spawn admission.
    pub(super) fn ensure_covers(&self, reserve: u64) -> Result<(), RpcError> {
        if let Some(max) = self.memory_max_bytes {
            if max < reserve {
                return Err(RpcError::domain(format!(
                    "memory_max_mb ({max} bytes) is below the memory reserve ({reserve} bytes)"
                )));
            }
        }
        Ok(())
    }
}

pub(super) fn requested_limits(
    config: &Config,
    agent: &str,
    cores_available: usize,
) -> Result<RequestedLimits> {
    let Some(provider) = config.agents.get(agent) else {
        return Ok(RequestedLimits::default());
    };
    let cpu_max = provider
        .cpu_max
        .as_ref()
        .and_then(|max| max.cores().ok())
        .map(|cores| cpu_quota(cores, cores_available))
        .transpose()?;
    Ok(RequestedLimits {
        memory_max_bytes: provider.memory_max_mb.map(|mb| mb * MIB),
        cpu_max,
        cpu_weight: provider.cpu_weight,
    })
}

impl<B: Backend> Engine<B> {
    pub(super) fn estimate(
        &self,
        signature: &CommandSignature,
        config: AdmissionConfig,
    ) -> Result<u64> {
        estimate_from_store(&self.store, signature, config)
    }

    pub(super) fn agent_estimate(
        &self,
        agent: &str,
        repo: &Path,
        config: &Config,
        provider: &AgentConfig,
        capacity: u64,
        binary: Option<&BinaryIdentity>,
    ) -> Result<(u64, ResourceSource)> {
        let (signature, legacy) = agent_signatures(repo, agent, provider)?;
        let peaks = self.store.agent_peaks(&signature, &legacy)?;
        let quantile = quantile(&peaks, config.admission.estimate_quantile);
        let bound = if let Some(binary) = binary.filter(|_| capacity > 0) {
            active_bound(
                self.store
                    .bound_samples(&signature, binary, config.history.limited_ttl_runs)?,
                config.history,
                chrono::Utc::now().timestamp(),
                capacity,
                None,
            )
        } else {
            None
        };
        let estimate = match (quantile, bound) {
            (_, Some(bound)) => {
                let inflated = config.admission.inflate_bytes(bound.bytes);
                if bound.capped || inflated > bound.cap {
                    eprintln!("vivarium: memory history for {agent} reached its reservation cap. Review or set a manual memory max with --memory-max or memory_max_mb.");
                }
                let from_quantile = quantile.map_or(0, |peak| config.admission.inflate_bytes(peak));
                config
                    .admission
                    .floor_bytes(from_quantile.max(inflated.min(bound.cap)))
            }
            (quantile, None) => config.admission.estimate_bytes(quantile),
        };
        let source = if quantile.is_some() || bound.is_some() {
            ResourceSource::History
        } else {
            ResourceSource::Default
        };
        Ok((estimate, source))
    }

    pub(super) fn legacy_uncapped_estimate(&self, agent: &Agent, config: &Config) -> Result<u64> {
        let fallback = agent
            .estimate
            .max(config.admission.estimate_bytes(None))
            .max(AdmissionConfig::default().estimate_bytes(None));
        let Some(provider) = agent
            .command
            .as_ref()
            .or_else(|| config.agents.get(&agent.provider))
        else {
            return Ok(fallback);
        };
        let capacity = self
            .backend
            .platform()
            .host_memory()
            .map_or(0, |host| host.total);
        let binary = binary_identity(&agent.repo, &provider.cmd);
        let (estimate, _) = self.agent_estimate(
            &agent.provider,
            &agent.repo,
            config,
            provider,
            capacity,
            binary.as_ref(),
        )?;
        Ok(fallback.max(estimate))
    }

    pub(super) fn agent_for_run(&self, run: &Run) -> Option<&Agent> {
        let request_id = run.request_id.as_ref()?;
        self.agents
            .values()
            .find(|agent| agent.request_id.as_ref() == Some(request_id))
    }

    pub(super) fn ensure_admission_capacity(
        &self,
        sample: &AdmissionSample,
        reservation: Option<u64>,
    ) -> Result<()> {
        let memory = self.admission.check_memory(sample, reservation);
        if memory.exceeds_capacity(memory.r_new_bytes) {
            return Err(RpcError::domain(memory.capacity_diagnostic()).into());
        }
        Ok(())
    }

    pub(super) fn submit_admission(
        &mut self,
        agent: Agent,
        job: Job,
        sample: AdmissionSample,
    ) -> Result<()> {
        let decision = self.admission.submit(job, sample)?;
        self.finish_submission(agent, decision)
    }

    pub(super) fn finish_submission(&mut self, agent: Agent, decision: Decision) -> Result<()> {
        self.record_admission(
            "admission",
            Some(&agent.id),
            decision.reason.as_str(),
            &decision.memory,
        );
        if decision.admitted() {
            self.apply_admission(decision)?;
        } else {
            self.update_queue_reason(agent, decision.reason, &decision.memory)?;
        }
        Ok(())
    }

    pub(super) fn update_queue_reason(
        &mut self,
        agent: Agent,
        reason: Reason,
        memory: &MemoryDecision,
    ) -> Result<bool> {
        let display = if reason == Reason::ReservationExceedsCapacity {
            format!("{} ({})", reason.as_str(), memory.capacity_diagnostic())
        } else if memory.a_bound == vivarium_core::admission::MemoryBound::Unavailable {
            // D98: the queue reason names the fail-closed cause.
            "domain_metrics_unavailable".to_owned()
        } else {
            reason.as_str().into()
        };
        if agent.reason.as_deref() != Some(&display) {
            let state = agent.state;
            self.change(agent, state, &display, None)?;
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) fn record_admission(
        &self,
        kind: &str,
        agent: Option<&AgentId>,
        reason: &str,
        memory: &MemoryDecision,
    ) {
        let event = Event {
            ts: timestamp(),
            agent: agent.cloned(),
            kind: kind.into(),
            reason: Some(reason.into()),
            from: None,
            to: None,
            mem_mb: None,
            snapshot: None,
            count: None,
            errno: None,
            admission_memory: Some(AvailableMemory {
                bytes: memory.a_bytes,
                bound: memory.a_bound.clone(),
            }),
            admission_total: Some(memory.total.clone()),
            admission_fallback_reason: memory.cgroup_fallback_reason.clone(),
            diagnostic: (reason == Reason::ReservationExceedsCapacity.as_str())
                .then(|| memory.capacity_diagnostic()),
        };
        if self.store.event(&event).is_err() {
            eprintln!("vivarium: cannot record admission decision");
        }
    }

    pub(super) fn apply_admission(&mut self, decision: Decision) -> Result<()> {
        let mut agent = self.get(&decision.id)?;
        if !agent.state.treatment().requires_admission
            || agent.ownership.is_some()
            || self.flights.contains_key(&decision.id)
        {
            bail!("stored agent state does not match the queue");
        }
        agent.estimate = decision.memory.r_new_bytes;
        if let Err(err) = self.start_launch(agent) {
            self.admission.finish(&decision.id);
            let agent = self.get(&decision.id)?;
            self.change(agent, AgentState::Error, "launch_failed", None)?;
            return Err(err);
        }
        Ok(())
    }
}
