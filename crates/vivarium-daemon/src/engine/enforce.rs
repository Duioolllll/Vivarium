use vivarium_core::pressure::{Action, AgentPressure, Level, PressureLevels, PressureSample};
use vivarium_core::{Psi, PsiResource};

use super::*;
use crate::store::Sample;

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

impl<B: Backend> Engine<B> {
    pub(super) fn tick(&mut self) -> Result<()> {
        let host = self.backend.platform().host_memory().ok();
        let mut candidates = Vec::new();
        let active: Vec<_> = self
            .agents
            .values()
            .filter(|a| a.ownership.is_some())
            .cloned()
            .collect();
        for mut agent in active {
            let verified = self.verify(&agent).is_ok();
            let usage = self.sample(&agent.id);
            if !verified {
                self.observe_unverified(agent)?;
            } else if agent.stop_intent.is_some() {
                let _ = self.finish_stop(&mut agent);
            } else {
                let reason = if agent.state.treatment().requires_admission
                    || agent.reason.as_deref() == Some("launch_failed")
                {
                    Some("launch_recovered")
                } else if agent.state == AgentState::Error {
                    Some("ownership_reverified")
                } else {
                    None
                };
                if let Some(reason) = reason {
                    let (state, reason) = agent.verified_state(reason);
                    self.change(agent.clone(), state, reason, None)?;
                    agent.state = state;
                }
                self.detect(&mut agent)?;
                let record = agent.ownership.as_ref().expect("active agent has a record");
                candidates.push(AgentPressure {
                    id: agent.id,
                    priority: agent.priority,
                    state: agent.state,
                    memory_current: usage,
                    swap_room_bytes: self.backend.swap_room(record),
                    // TODO: the platform needs safe discovery and stop operations
                    // for owned idle dev servers before offering them as candidates.
                    has_idle_dev_server: false,
                });
            }
        }

        let Some(memory) = host else {
            self.pressure_label = Some("unavailable".into());
            return Ok(());
        };
        let plan = self.pressure.tick(
            PressureSample {
                now: self.start.elapsed(),
                memory,
                memory_psi: self.psi(PsiResource::Memory),
                cpu_psi: self.psi(PsiResource::Cpu),
                io_psi: self.psi(PsiResource::Io),
            },
            &self.caps,
            &candidates,
        );
        self.pressure_label = pressure_label(plan.levels);
        for action in plan.actions {
            // Best-effort per target: a departed agent must not prevent the
            // remaining pressure actions or admission updates from running.
            if self.enforce(action).is_err() {
                eprintln!("vivarium: cannot apply pressure response");
            }
        }

        while self
            .agents
            .values()
            .any(|agent| agent.state.treatment().requires_admission && agent.ownership.is_none())
        {
            let host = self.admission_memory();
            let Some(decision) = self.admission.retry_next(host) else {
                break;
            };
            if !decision.admitted() {
                break;
            }
            self.apply_admission(decision)?;
        }
        Ok(())
    }

    pub(super) fn admission_memory(&mut self) -> HostMemory {
        let platform = self.backend.platform();
        for agent in self.agents.values() {
            let Some(record) = &agent.ownership else {
                continue;
            };
            let usage = self
                .backend
                .verify(record)
                .ok()
                .and_then(|()| platform.usage(&agent.id).ok())
                .map_or(Metric::Unavailable, |sample| {
                    Metric::Value(sample.memory_current)
                });
            self.admission.update_usage(&agent.id, usage);
        }
        // Gate child usage is not separately attributable, so it remains
        // unavailable and the full build reservation stays in the ledger.
        platform.host_memory().unwrap_or(UNKNOWN_MEMORY)
    }

    fn psi(&self, resource: PsiResource) -> Metric<Psi> {
        self.backend
            .platform()
            .host_psi(resource)
            .unwrap_or(Metric::Unavailable)
    }

    fn sample(&mut self, id: &AgentId) -> Metric<u64> {
        let Ok(sample) = self.backend.platform().usage(id) else {
            self.admission.update_usage(id, Metric::Unavailable);
            // Keep the previous counters for recording a completed session.
            return Metric::Unavailable;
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
            },
        );
        memory
    }

    pub(super) fn record_agent_history(&self, agent: &Agent) -> Result<()> {
        let Some(metrics) = self.metrics.get(&agent.id) else {
            return Ok(());
        };
        let (Metric::Value(memory), Metric::Value(cpu)) =
            (metrics.sample.memory_peak, metrics.sample.cpu_usage_usec)
        else {
            return Ok(());
        };
        let config = load_config(&self.paths.config, Some(&agent.repo))?;
        if let Some(provider) = config.agents.get(&agent.provider) {
            let signature = CommandSignature::new(&agent.repo, std::slice::from_ref(&provider.cmd));
            self.store.sample(
                &signature_string(&signature)?,
                &Sample {
                    peak_bytes: memory,
                    cpu_usec: cpu,
                },
            )?;
        }
        Ok(())
    }

    pub(super) fn enforce(&mut self, action: Action) -> Result<()> {
        match action {
            Action::SetAdmissionBlocked(blocked) => self.admission.set_blocked(blocked),
            Action::SetGateTokenLimit(limit) => self.gate.set_token_limit(limit),
            Action::SetMemoryHigh { agent, bytes } => {
                let mut entry = self.get(&agent)?;
                self.verify(&entry)?;
                let limit = bytes.unwrap_or(entry.memory_max);
                self.backend.platform().set_limits(
                    &agent,
                    &Limits {
                        memory_high: Some(limit),
                        ..Limits::default()
                    },
                )?;
                entry.throttle.memory_high = bytes.is_some();
                self.mark_throttle(entry)?;
            }
            Action::Reclaim { agent, bytes } => {
                let entry = self.get(&agent)?;
                self.verify(&entry)?;
                self.backend.platform().reclaim(&agent, bytes)?;
            }
            Action::Evict(id) => self.evict(&id)?,
            Action::SetCpuWeight(value) => {
                self.cpu_weight = value;
                self.apply_background_limits(&Limits {
                    cpu_weight: Some(value.unwrap_or(100)),
                    ..Limits::default()
                });
            }
            Action::SetCpuMax(value) => {
                self.cpu_max = value;
                if let Some(limit) = value {
                    self.apply_background_limits(&Limits {
                        cpu_max: Some(limit),
                        ..Limits::default()
                    });
                } else {
                    for entry in self.background() {
                        if let Ok(record) = self.verify(entry) {
                            let _ = self.backend.clear_cpu_max(record);
                        }
                    }
                }
            }
            Action::FreezeChildren(ref id) | Action::ThawChildren(ref id) => {
                let freeze = matches!(action, Action::FreezeChildren(_));
                let mut entry = self.get(id)?;
                self.verify(&entry)?;
                self.backend.platform().freeze_children(id, freeze)?;
                entry.throttle.cpu_freeze = freeze;
                self.mark_throttle(entry)?;
            }
            Action::SetIoWeight(value) => {
                self.io_weight = value;
                for entry in self.background() {
                    if let Ok(record) = self.verify(entry) {
                        let _ = self.backend.set_io_weight(record, value);
                    }
                }
            }
            Action::StopIdleDevServer(_) => {}
        }
        Ok(())
    }

    fn background(&self) -> impl Iterator<Item = &Agent> {
        self.agents.values().filter(|agent| {
            agent.priority == Priority::Background && agent.state.treatment().has_live_scope
        })
    }

    fn apply_background_limits(&self, limits: &Limits) {
        for entry in self.background() {
            if self.verify(entry).is_ok() {
                let _ = self.backend.platform().set_limits(&entry.id, limits);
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

    fn evict(&mut self, id: &AgentId) -> Result<()> {
        let mut agent = self.get(id)?;
        let record = self.verify(&agent)?;
        let config = load_config(&self.paths.config, Some(&agent.repo))?;
        let cp = self
            .backend
            .snapshot(record, &config.worktree.copy_untracked)?;
        self.store.snapshot(id, cp, &timestamp())?;
        agent.stop_intent = Some(StopIntent {
            state: AgentState::Evicted,
            reason: "memory_pressure".into(),
            checkpoint: Some(cp),
        });
        self.put(agent.clone(), None)?;
        self.finish_stop(&mut agent)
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
