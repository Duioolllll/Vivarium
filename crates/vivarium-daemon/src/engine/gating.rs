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
            bail!("gate에는 build 클래스와 실행할 명령이 필요합니다");
        }
        if self.tickets.contains_key(&client) {
            bail!("이 연결에는 이미 게이트 요청이 있습니다");
        }
        let cwd = request
            .cwd
            .canonicalize()
            .context("게이트 작업 디렉터리를 확인할 수 없습니다")?;
        let agent = match request.agent {
            Some(id) => Some(self.get(&id)?),
            None => self
                .agents
                .values()
                .find(|a| {
                    a.worktree
                        .as_ref()
                        .is_some_and(|path| cwd.starts_with(path))
                })
                .cloned(),
        };
        let (worktree, repo) = match agent.as_ref() {
            Some(a) => {
                let record = self.verify(a)?;
                if a.stop_intent.is_some() {
                    bail!("종료 중인 에이전트입니다");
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
            bail!("같은 명령이 이 작업 트리에서 이미 대기 중이거나 실행 중입니다");
        }
        let config = load_config(&self.paths.config, Some(&repo))
            .context("저장소 설정을 읽을 수 없습니다")?;
        let signature = CommandSignature::new(repo, &request.argv);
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
        let decision = self.gate.request_with_timeout(
            &mut self.admission,
            key.clone(),
            Some(estimate),
            self.host_memory.unwrap_or(UNKNOWN_MEMORY),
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
            .context("게이트 대기 요청이 없습니다")?;
        if ticket.granted {
            self.tickets.insert(client, ticket);
            return Ok(json!({"status":"granted"}));
        }
        if let Some(id) = &ticket.agent {
            let agent = self.get(id)?;
            if agent.stop_intent.is_some() || self.verify(&agent).is_err() {
                self.gate.cancel(&ticket.key);
                bail!("에이전트의 게이트 요청이 취소됐습니다");
            }
        }
        let decision = self.gate.poll(
            &mut self.admission,
            &ticket.key,
            self.host_memory.unwrap_or(UNKNOWN_MEMORY),
            self.start.elapsed(),
        );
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
                bail!("게이트 요청 상태가 바뀌었습니다")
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
            .context("실행 중인 게이트 요청이 없습니다")?;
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
