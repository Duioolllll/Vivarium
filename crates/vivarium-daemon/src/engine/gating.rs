use vivarium_core::gate::{GateDecision, GateKey, WaitReason};

use super::*;
use crate::store::Sample;

#[derive(Deserialize)]
pub(super) struct Acquire {
    class: String,
    argv: Vec<String>,
    cwd: PathBuf,
    agent: Option<AgentId>,
}

#[derive(Deserialize)]
pub(super) struct Finish {
    sample: Option<Sample>,
}

pub(super) struct Ticket {
    pub(super) agent: Option<AgentId>,
    pub(super) position: Option<usize>,
    key: GateKey,
    signature: String,
    granted: bool,
}

impl<B: Backend> Engine<B> {
    pub(super) fn acquire(&mut self, client: u64, request: Acquire) -> Result<Value> {
        if request.class != "build" || request.argv.first().map_or(true, String::is_empty) {
            bail!("gate needs the build class and a command");
        }
        if self.tickets.contains_key(&client) {
            bail!("this connection already has a gate request");
        }
        let cwd = request
            .cwd
            .canonicalize()
            .context("cannot resolve the gate working directory")?;
        let agent = match request.agent {
            Some(id) => Some(self.get(&id)?),
            None => self
                .agents
                .values()
                .find(|a| {
                    a.state.treatment().has_live_scope
                        && a.ownership.is_some()
                        && a.stop_intent.is_none()
                        && a.worktree
                            .as_ref()
                            .is_some_and(|path| cwd.starts_with(path))
                })
                .cloned(),
        };
        let (worktree, repo) = match agent.as_ref() {
            Some(a) => {
                let record = self.verify(a)?;
                if !a.state.treatment().has_live_scope || a.stop_intent.is_some() {
                    bail!("agent is not available for build gating");
                }
                (record.worktree.clone(), a.repo.clone())
            }
            None => {
                let worktree = repository(&cwd).unwrap_or(cwd);
                (worktree.clone(), worktree)
            }
        };
        let key = GateKey::new(&request.argv, worktree);
        if self.tickets.values().any(|ticket| ticket.key == key) {
            bail!("the same command is already queued or running in this worktree");
        }
        let config = load_config(&self.paths.config, Some(&repo))
            .context("cannot read the repository config")?;
        let signature = CommandSignature::new(repo, &request.argv);
        // Docker uses a build reservation for the lifetime of the gate
        // connection. Containers that outlive the CLI have no reservation.
        let estimate = self
            .estimate(&signature, config.admission.default_estimate_mb * MB)?
            .max(1)
            .max(
                config
                    .external
                    .docker
                    .reservation_bytes(&request.argv)
                    .unwrap_or(0),
            );
        let host = self.admission_memory();
        let decision = self.gate.request_with_timeout(
            &mut self.admission,
            key.clone(),
            Some(estimate),
            host,
            self.start.elapsed(),
            Duration::from_secs(config.gate.build.max_wait_s),
        );
        let ticket = Ticket {
            agent: agent.map(|a| a.id),
            key,
            signature: signature_string(&signature)?,
            position: None,
            granted: false,
        };
        self.gate_reply(client, ticket, decision)
    }

    pub(super) fn poll_gate(&mut self, client: u64) -> Result<Value> {
        let ticket = self
            .tickets
            .remove(&client)
            .context("no pending gate request")?;
        if ticket.granted {
            self.tickets.insert(client, ticket);
            return Ok(json!({"status":"granted"}));
        }
        if let Some(id) = &ticket.agent {
            let agent = self.get(id)?;
            if !agent.state.treatment().has_live_scope
                || agent.stop_intent.is_some()
                || self.verify(&agent).is_err()
            {
                self.gate.cancel(&ticket.key);
                bail!("the agent's gate request was cancelled");
            }
        }
        let host = self.admission_memory();
        let decision = self
            .gate
            .poll(&mut self.admission, &ticket.key, host, self.start.elapsed());
        self.gate_reply(client, ticket, decision)
    }

    fn gate_reply(
        &mut self,
        client: u64,
        mut ticket: Ticket,
        decision: GateDecision,
    ) -> Result<Value> {
        let id = ticket.agent.clone();
        let reply = match decision {
            GateDecision::Granted(_) => {
                ticket.granted = true;
                ticket.position = None;
                self.tickets.insert(client, ticket);
                json!({"status":"granted"})
            }
            GateDecision::Waiting { position, reason } => {
                ticket.position = Some(position);
                self.tickets.insert(client, ticket);
                let reason = match reason {
                    WaitReason::QueueOrder => "gate_queue",
                    WaitReason::Pressure => "gate_pressure",
                    WaitReason::Tokens => "gate_tokens",
                    WaitReason::Memory(_) => "gate_memory",
                };
                if let Some(id) = &id {
                    let agent = self.get(id)?;
                    if agent.state != AgentState::Throttled
                        && agent.reason.as_deref() != Some(reason)
                    {
                        self.change(agent, AgentState::Gated, reason, None)?;
                    }
                }
                return Ok(json!({"status":"waiting","position":position}));
            }
            GateDecision::TimedOut(timeout) => {
                self.gate.park(&ticket.key);
                json!({"status":"timed_out","position":timeout.position,"stderr":timeout.stderr})
            }
            GateDecision::AlreadyRunning | GateDecision::NotWaiting => {
                bail!("gate request state changed")
            }
        };
        self.clear_gate_state(id.as_ref())?;
        Ok(reply)
    }

    pub(super) fn finish_gate(&mut self, client: u64, finish: Finish) -> Result<()> {
        let ticket = self
            .tickets
            .get(&client)
            .filter(|t| t.granted)
            .context("no running gate request")?;
        let sample_result = finish
            .sample
            .as_ref()
            .map(|sample| self.store.sample(&ticket.signature, sample))
            .transpose();
        self.disconnect(client);
        sample_result?;
        Ok(())
    }

    pub(super) fn disconnect(&mut self, client: u64) {
        if let Some(ticket) = self.tickets.remove(&client) {
            if ticket.granted {
                self.gate.release(&mut self.admission, &ticket.key);
            } else {
                self.gate.park(&ticket.key);
            }
            let _ = self.clear_gate_state(ticket.agent.as_ref());
        }
    }

    fn clear_gate_state(&mut self, id: Option<&AgentId>) -> Result<()> {
        let Some(id) = id else { return Ok(()) };
        if !self
            .tickets
            .values()
            .any(|t| t.agent.as_ref() == Some(id) && !t.granted)
        {
            let agent = self.get(id)?;
            if agent.state == AgentState::Gated {
                self.change(agent, AgentState::Running, "gate_wait_ended", None)?;
            }
        }
        Ok(())
    }
}
