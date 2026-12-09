use vivarium_core::gate::{GateDecision, GateKey, WaitReason};

use super::*;
use crate::docker::{Discovery, Injection, ProcessIdentity};
use crate::store::{Build, Sample, UsageSource};

#[derive(Deserialize)]
pub(super) struct Acquire {
    class: String,
    argv: Vec<String>,
    cwd: PathBuf,
    pub(super) agent: Option<AgentId>,
    launcher: Option<u32>,
    docker: Option<Discovery>,
    #[serde(default)]
    docker_untrackable: bool,
}

pub(super) struct PreparedAcquire {
    request: Acquire,
    cwd: PathBuf,
    agent: Option<OwnershipRecord>,
    repo: PathBuf,
    config: Config,
}

impl Acquire {
    pub(super) fn prepare<B: Backend>(
        self,
        backend: &B,
        config_path: &Path,
        targets: Vec<Agent>,
    ) -> Result<PreparedAcquire> {
        if self.class != "build" || self.argv.first().map_or(true, String::is_empty) {
            bail!("gate needs the build class and a command");
        }
        let cwd = self
            .cwd
            .canonicalize()
            .context("cannot resolve the gate working directory")?;
        let agent = match &self.agent {
            Some(id) => Some(
                targets
                    .iter()
                    .find(|agent| &agent.id == id)
                    .context("agent not found")?,
            ),
            None => targets.iter().find(|agent| {
                agent
                    .worktree
                    .as_ref()
                    .is_some_and(|path| cwd.starts_with(path))
            }),
        };
        let (ownership, repo) = if let Some(agent) = agent {
            let record = agent.ownership.as_ref().context("agent is not running")?;
            if self.launcher.is_none() {
                work::verify(backend, record)?;
            }
            (Some(record.clone()), agent.repo.clone())
        } else {
            (None, repository(&cwd).unwrap_or_else(|_| cwd.clone()))
        };
        let config =
            load_config(config_path, Some(&repo)).context("cannot read the repository config")?;
        Ok(PreparedAcquire {
            request: self,
            cwd,
            agent: ownership,
            repo,
            config,
        })
    }
}

#[derive(Deserialize)]
pub(super) struct Finish {
    sample: Option<Sample>,
    build: Option<PathBuf>,
}

#[derive(Deserialize)]
pub(super) struct Started {
    pid: u32,
}

pub(super) struct Ticket {
    pub(super) agent: Option<AgentId>,
    pub(super) position: Option<usize>,
    memory_wait_logged: bool,
    key: GateKey,
    signature: String,
    granted: bool,
    preparation: Option<u64>,
    failure: Option<String>,
    estimate: u64,
    launcher: Option<u32>,
    build: Option<BuildCgroup>,
    docker_plan: Option<(Discovery, u64, Vec<String>)>,
    docker_key: Option<String>,
    docker_label: Option<Injection>,
    docker_untrackable: bool,
}

impl Ticket {
    fn granted_reply(&self) -> Value {
        let mut reply = json!({"status": "granted"});
        if let Some(build) = &self.build {
            reply["build"] = json!(build);
        }
        if let Some(label) = &self.docker_label {
            reply["docker_label"] = json!(label);
        }
        if self.docker_key.is_some() {
            reply["docker_tracked"] = json!(true);
        }
        if self.docker_untrackable {
            reply["docker_untrackable"] = json!(true);
        }
        reply
    }
}

impl<B: Backend> Engine<B> {
    pub(super) fn acquire(&mut self, client: u64, prepared: PreparedAcquire) -> Result<Value> {
        if self.tickets.contains_key(&client) {
            bail!("this connection already has a gate request");
        }
        let PreparedAcquire {
            request,
            cwd,
            agent,
            repo,
            config,
        } = prepared;
        let worktree = if let Some(record) = &agent {
            let current = self.get(&record.agent)?;
            anyhow::ensure!(
                current.ownership.as_ref() == Some(record)
                    && current.state.treatment().has_live_scope
                    && current.stop_intent.is_none(),
                "agent is not available for build gating"
            );
            record.worktree.clone()
        } else {
            repo.clone()
        };
        let key = GateKey::new(&request.argv, worktree);
        if self.tickets.values().any(|ticket| ticket.key == key) {
            bail!("the same command is already queued or running in this worktree");
        }
        let signature = CommandSignature::new(repo, &request.argv);
        let docker_bytes = config
            .external
            .docker
            .reservation_bytes(&request.argv)
            .unwrap_or(0);
        let estimate = self
            .estimate(&signature, config.admission)?
            .max(1)
            .max(docker_bytes);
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
            agent: agent.map(|record| record.agent),
            key,
            signature: signature_string(&signature)?,
            position: None,
            memory_wait_logged: false,
            granted: false,
            preparation: None,
            failure: None,
            estimate,
            launcher: request.launcher,
            build: None,
            docker_plan: request
                .docker
                .filter(|plan| docker_bytes > 0 && plan.matches(&request.argv, &cwd))
                .map(|plan| (plan, docker_bytes, request.argv)),
            docker_key: None,
            docker_label: None,
            docker_untrackable: docker_bytes > 0 && request.docker_untrackable,
        };
        self.gate_reply(client, ticket, decision)
    }

    pub(super) fn gate_poll_target(&self, client: u64) -> Option<OwnershipRecord> {
        let ticket = self.tickets.get(&client)?;
        if ticket.granted
            || ticket.preparation.is_some()
            || ticket.launcher.is_some()
            || ticket.failure.is_some()
        {
            return None;
        }
        self.agents.get(ticket.agent.as_ref()?)?.ownership.clone()
    }

    pub(super) fn poll_gate(
        &mut self,
        client: u64,
        verified: Option<OwnershipRecord>,
    ) -> Result<Value> {
        let ticket = self
            .tickets
            .remove(&client)
            .context("no pending gate request")?;
        if let Some(error) = &ticket.failure {
            bail!("{error}");
        }
        if ticket.preparation.is_some() {
            self.tickets.insert(client, ticket);
            return Ok(json!({"status":"preparing"}));
        }
        if ticket.granted {
            let reply = ticket.granted_reply();
            self.tickets.insert(client, ticket);
            return Ok(reply);
        }
        if let Some(id) = &ticket.agent {
            let agent = self.get(id)?;
            if !agent.state.treatment().has_live_scope
                || agent.stop_intent.is_some()
                || (ticket.launcher.is_none()
                    && (verified.is_none() || agent.ownership != verified))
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
            GateDecision::Granted(memory) => {
                self.record_admission("gate_admission", id.as_ref(), "admitted", &memory);
                ticket.granted = true;
                ticket.position = None;
                ticket.estimate = memory.r_new_bytes;
                if let (Some(agent), Some(launcher)) = (&ticket.agent, ticket.launcher) {
                    let ownership = self.get(agent)?.ownership.context("agent is not running")?;
                    let generation = self.next_generation(agent);
                    if let Err(error) =
                        self.prepare_gate_build(client, generation, ownership, launcher)
                    {
                        self.gate.release(&mut self.admission, &ticket.key);
                        return Err(error);
                    }
                    ticket.preparation = Some(generation);
                    self.tickets.insert(client, ticket);
                    json!({"status":"preparing"})
                } else {
                    self.complete_gate_grant(client, ticket)?
                }
            }
            GateDecision::Waiting { position, reason } => {
                ticket.position = Some(position);
                let reason = match reason {
                    WaitReason::QueueOrder => "gate_queue",
                    WaitReason::Pressure => "gate_pressure",
                    WaitReason::Tokens => "gate_tokens",
                    WaitReason::Memory(memory) => {
                        if !ticket.memory_wait_logged {
                            self.record_admission("gate_admission", id.as_ref(), "memory", &memory);
                            ticket.memory_wait_logged = true;
                        }
                        "gate_memory"
                    }
                };
                self.tickets.insert(client, ticket);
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

    pub(super) fn finish_gate_preparation(
        &mut self,
        client: u64,
        generation: u64,
        ownership: &OwnershipRecord,
        result: Result<Option<BuildCgroup>>,
    ) {
        let Some(mut ticket) = self.tickets.remove(&client) else {
            if let Ok(Some(build)) = result {
                let _ = self.queue_build_cleanup(build, false);
            }
            return;
        };
        if ticket.preparation != Some(generation) {
            self.tickets.insert(client, ticket);
            if let Ok(Some(build)) = result {
                let _ = self.queue_build_cleanup(build, false);
            }
            return;
        }
        ticket.preparation = None;
        let available = self.agents.get(&ownership.agent).is_some_and(|agent| {
            agent.ownership.as_ref() == Some(ownership)
                && agent.stop_intent.is_none()
                && agent.state.treatment().has_live_scope
        });
        match result {
            Ok(cgroup) if available => {
                ticket.build = cgroup;
                if self.complete_gate_grant(client, ticket).is_err() {
                    eprintln!("vivarium: cannot finish preparing the build");
                }
            }
            other => {
                if let Ok(Some(build)) = other {
                    let _ = self.queue_build_cleanup(build, false);
                }
                self.gate.release(&mut self.admission, &ticket.key);
                ticket.failure = Some("cannot prepare the owned build cgroup".into());
                ticket.granted = false;
                self.tickets.insert(client, ticket);
            }
        }
    }

    fn complete_gate_grant(&mut self, client: u64, mut ticket: Ticket) -> Result<Value> {
        let setup = (|| {
            if let Some((plan, bytes, argv)) = ticket.docker_plan.take() {
                let key = self
                    .docker
                    .watch(&mut self.store, &plan, bytes, ticket.launcher)
                    .context("cannot persist the Docker reservation")?;
                ticket.docker_label = plan.inject_label(&argv, &key, ticket.agent.as_ref());
                self.admission.set_external_reservation(key.clone(), bytes);
                ticket.docker_key = Some(key);
                ticket.estimate = ticket.estimate.saturating_sub(bytes);
                self.gate
                    .set_estimate(&mut self.admission, &ticket.key, ticket.estimate);
            }
            if let (Some(cgroup), Some(agent)) = (&ticket.build, &ticket.agent) {
                let build = Build {
                    cgroup: cgroup.clone(),
                    agent: agent.clone(),
                    key: ticket.key.clone(),
                    signature: ticket.signature.clone(),
                    estimate: ticket.estimate,
                    command: None,
                    lingering: false,
                    fallback_sample: None,
                    peak: None,
                    cpu: None,
                    current: None,
                };
                self.store
                    .save_build(&build, None)
                    .context("cannot persist the build reservation")?;
                self.builds.insert(cgroup.path.clone(), build);
            }
            Ok(())
        })();
        if let Err(error) = setup {
            if let Some(cgroup) = ticket.build {
                let _ = self.queue_build_cleanup(cgroup, false);
            }
            if let Some(key) = &ticket.docker_key {
                self.docker.handoff(&mut self.admission, key);
            }
            self.gate.release(&mut self.admission, &ticket.key);
            self.clear_gate_state(ticket.agent.as_ref())?;
            return Err(error);
        }
        let reply = ticket.granted_reply();
        self.tickets.insert(client, ticket);
        Ok(reply)
    }

    pub(super) fn start_build(&mut self, client: u64, started: Started) -> Result<()> {
        let cgroup = self
            .tickets
            .get(&client)
            .and_then(|ticket| ticket.build.as_ref())
            .context("no running build cgroup")?;
        let mut build = self
            .builds
            .get(&cgroup.path)
            .cloned()
            .context("unknown build cgroup")?;
        let command =
            ProcessIdentity::read(started.pid).context("cannot identify the build command")?;
        build.command = Some(command);
        self.store.save_build(&build, None)?;
        self.builds.insert(cgroup.path.clone(), build);
        Ok(())
    }

    pub(super) fn finish_gate(&mut self, client: u64, finish: Finish) -> Result<()> {
        let ticket = self
            .tickets
            .get(&client)
            .filter(|ticket| ticket.granted && ticket.preparation.is_none());
        let path = ticket
            .and_then(|ticket| ticket.build.as_ref().map(|build| build.path.clone()))
            .or(finish.build);
        if let Some(path) = path {
            if self
                .builds
                .get(&path)
                .is_some_and(|build| build.command.as_ref().is_some_and(ProcessIdentity::live))
            {
                bail!("the build command is still running");
            }
            self.advance_build(&path, true, finish.sample)?;
            self.release_ticket(client);
            return Ok(());
        }
        let ticket = ticket.context("no running gate request")?;
        let recorded = finish
            .sample
            .as_ref()
            .map(|sample| self.store.sample(&ticket.signature, sample))
            .transpose();
        self.release_ticket(client);
        recorded?;
        Ok(())
    }

    pub(super) fn disconnect(&mut self, client: u64) {
        self.deferred_control.remove(&client);
        self.release_ticket(client);
    }

    pub(super) fn recover_builds(&mut self) -> Result<()> {
        // Grant replies are sent only after recording the cgroup identity.
        // Check the population of each registered build before admitting work.
        self.builds = self.store.builds()?;
        for build in self.builds.values().filter(|build| !build.lingering) {
            self.gate
                .recover(&mut self.admission, build.key.clone(), build.estimate);
        }
        for path in self.builds.keys().cloned().collect::<Vec<_>>() {
            self.advance_build(&path, false, None)?;
        }
        Ok(())
    }

    pub(super) fn update_gate_tracking(&mut self) {
        let connected: std::collections::BTreeSet<_> = self
            .tickets
            .values()
            .filter_map(|ticket| ticket.build.as_ref().map(|build| build.path.clone()))
            .collect();
        for path in self.builds.keys().cloned().collect::<Vec<_>>() {
            if connected.contains(&path) {
                self.sample_build(&path);
            } else if self.advance_build(&path, false, None).is_err() {
                eprintln!("vivarium: cannot update a build reservation");
            }
        }
        if self
            .docker
            .tick(&mut self.store, &mut self.admission)
            .is_err()
        {
            eprintln!("vivarium: cannot update Docker container reservations");
        }
    }

    pub(super) fn sample_builds(&mut self) {
        for path in self.builds.keys().cloned().collect::<Vec<_>>() {
            self.sample_build(&path);
        }
    }

    fn sample_build(&mut self, path: &Path) {
        let Some(build) = self.builds.get_mut(path) else {
            return;
        };
        match self.backend.build_usage(&build.cgroup) {
            Ok(usage) => build.observe(&usage),
            Err(_) => build.current = None,
        }
        self.account_build(path);
    }

    fn account_build(&mut self, path: &Path) {
        let build = &self.builds[path];
        let current = build.current.map_or(Metric::Unavailable, Metric::Value);
        if build.lingering {
            self.admission
                .set_lingering_build(build.id(), build.estimate, current);
        } else {
            self.gate
                .update_usage(&mut self.admission, &build.key, current);
        }
    }

    fn advance_build(
        &mut self,
        path: &Path,
        finished: bool,
        fallback: Option<Sample>,
    ) -> Result<()> {
        let Some(mut build) = self.builds.get(path).cloned() else {
            return Ok(());
        };
        // Even if the agent is now gone, reads and cleanup still use the
        // recorded cgroup inode. A failed read retains admission accounting.
        let usage = self.backend.build_usage(&build.cgroup).ok();
        let previous = (build.peak, build.cpu);
        match &usage {
            Some(usage) => build.observe(usage),
            None => build.current = None,
        }
        let done = finished
            || build
                .command
                .as_ref()
                .is_some_and(|command| !command.live());
        if fallback.is_some() {
            build.fallback_sample = fallback;
        }
        if usage.is_some_and(|usage| !usage.populated) {
            self.queue_build_cleanup(build.cgroup.clone(), true)
                .or_else(skip_busy)?;
        }
        if !build.lingering && done {
            build.lingering = true;
            let event = Event {
                ts: timestamp(),
                agent: Some(build.agent.clone()),
                kind: "build_lingering".into(),
                from: None,
                to: None,
                reason: None,
                mem_mb: build.current.map(|bytes| bytes / MB),
                snapshot: None,
                errno: None,
                count: None,
                admission_memory: None,
                admission_total: None,
                admission_fallback_reason: None,
                diagnostic: None,
            };
            self.store.save_build(&build, Some(&event))?;
            self.gate.release(&mut self.admission, &build.key);
        } else if finished || (build.peak, build.cpu) != previous {
            self.store.save_build(&build, None)?;
        }
        self.builds.insert(path.to_owned(), build);
        self.account_build(path);
        Ok(())
    }

    pub(super) fn finish_build_cleanup(&mut self, cgroup: &BuildCgroup) -> Result<()> {
        let Some(build) = self.builds.get(&cgroup.path) else {
            self.build_cleanup_retries.remove(&cgroup.path);
            return Ok(());
        };
        if build.cgroup.inode != cgroup.inode || build.cgroup.parent_inode != cgroup.parent_inode {
            self.build_cleanup_retries.remove(&cgroup.path);
            return Ok(());
        }
        let usage = BuildUsage {
            memory_peak: build.peak,
            cpu_usage_usec: build.cpu,
            ..BuildUsage::default()
        };
        let sample = build_sample(usage, build.fallback_sample.clone());
        self.store.finish_build(build, sample.as_ref())?;
        if build.lingering {
            self.admission.release_lingering_build(&build.id());
        } else {
            self.gate.release(&mut self.admission, &build.key);
        }
        self.builds.remove(&cgroup.path);
        self.build_cleanup_retries.remove(&cgroup.path);
        Ok(())
    }

    pub(super) fn defer_build_cleanup(&mut self, path: PathBuf, now: Duration, error: &str) {
        let retry = self
            .build_cleanup_retries
            .entry(path.clone())
            .or_insert(work::RetryState {
                attempts: 0,
                retry_at: Duration::ZERO,
                failed: false,
            });
        retry.attempts = retry
            .attempts
            .saturating_add(1)
            .min(work::BUILD_CLEANUP_RETRY_LIMIT);
        retry.failed = retry.attempts == work::BUILD_CLEANUP_RETRY_LIMIT;
        let delay = if retry.failed {
            work::BUILD_CLEANUP_FAILED_RETRY_DELAY
        } else {
            Duration::from_secs(1_u64 << (retry.attempts - 1))
                .min(work::BUILD_CLEANUP_RETRY_MAX_DELAY)
        };
        retry.retry_at = now.saturating_add(delay);
        let status = if retry.failed {
            format!(
                "reached {} retries; retaining reservation and continuing recovery retries",
                work::BUILD_CLEANUP_RETRY_LIMIT
            )
        } else {
            format!("attempt {}", retry.attempts)
        };
        eprintln!(
            "vivarium: build cleanup for {} {status}; retrying in {}s: {error}",
            path.display(),
            delay.as_secs()
        );
    }

    pub(super) fn lingering_builds(&self, agent: &AgentId) -> (usize, Option<u64>) {
        let mut builds = self
            .builds
            .values()
            .filter(|build| build.lingering && &build.agent == agent);
        let count = builds.clone().count();
        let bytes = builds.try_fold(0_u64, |total, build| {
            Some(total.saturating_add(build.current?))
        });
        (count, bytes.map(|bytes| bytes / MB))
    }

    pub(super) fn controlled_build_memory(&self, agent: &AgentId) -> u64 {
        self.builds
            .values()
            .filter(|build| &build.agent == agent)
            .filter_map(|build| build.current)
            .fold(0, u64::saturating_add)
    }

    fn release_ticket(&mut self, client: u64) {
        if let Some(ticket) = self.tickets.remove(&client) {
            if ticket.granted {
                if let Some(key) = &ticket.docker_key {
                    self.docker.handoff(&mut self.admission, key);
                }
                if ticket.build.is_none() {
                    self.gate.release(&mut self.admission, &ticket.key);
                }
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

fn build_sample(usage: BuildUsage, fallback: Option<Sample>) -> Option<Sample> {
    let mut sample = match fallback {
        Some(sample) => sample,
        None => Sample {
            peak_bytes: usage.memory_peak?,
            cpu_usec: usage.cpu_usage_usec?,
            memory_source: UsageSource::Cgroup,
            cpu_source: UsageSource::Cgroup,
        },
    };
    if let Some(peak) = usage.memory_peak {
        sample.peak_bytes = peak;
        sample.memory_source = UsageSource::Cgroup;
    }
    if let Some(cpu) = usage.cpu_usage_usec {
        sample.cpu_usec = cpu;
        sample.cpu_source = UsageSource::Cgroup;
    }
    Some(sample)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_memory_peak_preserves_wait4_peak_and_uses_cgroup_cpu() {
        let fallback = Sample {
            peak_bytes: 100,
            cpu_usec: 50,
            memory_source: UsageSource::Wait4,
            cpu_source: UsageSource::Wait4,
        };
        let usage = BuildUsage {
            memory_peak: None,
            cpu_usage_usec: Some(125),
            ..BuildUsage::default()
        };
        let sample = build_sample(usage, Some(fallback)).unwrap();
        assert_eq!(sample.peak_bytes, 100);
        assert_eq!(sample.cpu_usec, 125);
        assert_eq!(sample.memory_source, UsageSource::Wait4);
        assert_eq!(sample.cpu_source, UsageSource::Cgroup);
    }
}
