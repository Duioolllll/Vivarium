//! Pre-flight routing of RPC calls to lanes/flights.

use super::*;

impl<B: Backend> Engine<B> {
    pub(crate) fn submit_control(&mut self, client: u64, task: Task<B>) -> Result<()> {
        if self.workers.control.pending == CONTROL_CAPACITY {
            // Each connection can wait on one RPC or one build preparation.
            // Disconnect removes these entries before the connection is freed.
            self.deferred_control.insert(client, task);
            Ok(())
        } else {
            self.workers.submit(task, Lane::Control)
        }
    }

    pub(crate) fn schedule(&mut self, messages: crate::rpc::Requests) {
        let mut next = Duration::ZERO;
        loop {
            self.scheduler_step(&mut next, self.start.elapsed());
            let timeout = self
                .workers
                .timeout(next.saturating_sub(self.start.elapsed()));
            let message = messages.recv_timeout(timeout);
            let started = Instant::now();
            match message {
                Ok(Message::Request {
                    client,
                    method,
                    params,
                    deadline,
                    peer_pid,
                    reply,
                    fds,
                }) => {
                    // A stop or cleanup already accepted at ingress remains required
                    // even if the peer's reply deadline has passed.
                    if Instant::now() >= deadline && !crate::rpc::required(&method) {
                        let _ = reply.send(Err(RpcError::timeout()));
                    } else {
                        self.dispatch_before(
                            client,
                            &method,
                            params,
                            reply,
                            Some(deadline),
                            peer_pid,
                            fds,
                        );
                    }
                }
                Ok(Message::Events { after, reply }) => {
                    let _ = reply.send(self.store.events(after));
                }
                Ok(Message::Disconnect(client)) => self.disconnect(client),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            self.log_slow_step("request", started.elapsed(), self.start.elapsed());
        }
    }

    pub(crate) fn scheduler_step(&mut self, next: &mut Duration, now: Duration) {
        let started = Instant::now();
        self.drain_work(now);
        if now >= *next {
            *next = now + SAMPLE_INTERVAL;
            if let Err(err) = self.tick_at(now) {
                eprintln!("vivarium: scheduler update failed: {err:#}");
            }
            self.clean_retired_shims();
        }
        self.log_slow_step("update", started.elapsed(), self.start.elapsed());
    }

    pub(crate) fn log_slow_step(&mut self, kind: &str, elapsed: Duration, now: Duration) {
        if elapsed > SLOW_STEP
            && self.last_slow_step.map_or(true, |last| {
                now.saturating_sub(last) >= SLOW_STEP_LOG_INTERVAL
            })
        {
            self.last_slow_step = Some(now);
            eprintln!("vivarium: scheduler {kind} took {} ms", elapsed.as_millis());
        }
    }

    pub(crate) fn dispatch(&mut self, client: u64, method: &str, params: Value, reply: Responder) {
        self.dispatch_before(client, method, params, reply, None, None, Vec::new());
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn dispatch_before(
        &mut self,
        client: u64,
        method: &str,
        params: Value,
        reply: Responder,
        deadline: Option<Instant>,
        peer_pid: Option<u32>,
        fds: Vec<std::os::fd::OwnedFd>,
    ) {
        // A workload can open its gate connection immediately after exec,
        // before the launch worker has handed the verified run back to us.
        let target = match method {
            "gate.acquire" => params.get("agent"),
            "event" | "attach" => params.get("id"),
            _ => None,
        }
        .and_then(Value::as_str);
        if let Some(flight) = target.and_then(|id| self.flights.get_mut(&AgentId(id.to_owned()))) {
            if flight.kind == Work::Launch {
                flight
                    .waiting_calls
                    .push((client, method.to_owned(), params, reply));
                return;
            }
        }
        let result = match method {
            "run" => parse(params).and_then(|run: Run| {
                validate_request_id(run.request_id.as_deref())?;
                if let Some(agent) = self.agent_for_run(&run) {
                    let _ = reply.send(Ok(Reply::Value(json!(self.view(agent)))));
                    return Ok(());
                }
                let config_path = self.paths.config.clone();
                let reply = reply.clone();
                self.workers
                    .submit(
                        Box::new(move |_| {
                            let result = (|| {
                                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                                    return Err(RpcError::timeout().into());
                                }
                                let repo = repository(&run.repo)?;
                                let config =
                                    load_config(&config_path, Some(&repo)).map_err(|err| {
                                        if err.is::<vivarium_core::config::ConfigError>() {
                                            err
                                        } else {
                                            err.context("cannot read the repository config")
                                        }
                                    })?;
                                let binary = run_binary(&run, &repo, &config);
                                Ok(Box::new(PreparedRun {
                                    repo,
                                    config,
                                    binary,
                                }))
                            })();
                            Completion::Run(run, reply, deadline, result)
                        }),
                        Lane::Lifecycle,
                    )
                    .map_err(public_error)
            }),
            "resume" => parse(params).and_then(|Resume { id, request_id }| {
                validate_request_id(request_id.as_deref())?;
                self.resume(&id, request_id)
                    .map(|view| self.launch_reply(view, reply.clone()))
                    .map_err(public_error)
            }),
            "stop" => parse(params).and_then(|ById { id }| {
                self.request_stop(&id, reply.clone()).map_err(public_error)
            }),
            "restore" => parse(params).and_then(|Restore { id, cp, request_id }| {
                validate_request_id(request_id.as_deref())?;
                self.start_restore(&id, cp, request_id, Some(reply.clone()), deadline)
                    .map_err(public_error)
            }),
            "attach" => parse(params).and_then(|Attach { id, tty, term }| {
                let record = self.attach_target(&id, &tty, &term).map_err(public_error)?;
                self.prepare_request(client, reply.clone(), move |backend| {
                    verify(backend, &record)?;
                    let command = backend.attach(&record, &term);
                    Ok(PreparedRequest::Attach(record, Box::new(command), tty))
                })
                .map_err(public_error)
            }),
            "event" => parse(params).and_then(|Hook { id, kind }| {
                let record = self
                    .get(&id)
                    .and_then(|agent| agent.ownership.context("agent is not running"))
                    .map_err(public_error)?;
                self.prepare_request(client, reply.clone(), move |backend| {
                    verify(backend, &record)?;
                    Ok(PreparedRequest::Hook(record, kind))
                })
                .map_err(public_error)
            }),
            "gate.acquire" => parse(params).and_then(|request: gating::Acquire| {
                let paths = self.paths.clone();
                let targets = if let Some(id) = &request.agent {
                    vec![self.get(id).map_err(public_error)?]
                } else {
                    self.agents
                        .values()
                        .filter(|agent| {
                            agent.state.treatment().has_live_scope
                                && agent.ownership.is_some()
                                && agent.stop_intent.is_none()
                        })
                        .cloned()
                        .collect()
                };
                self.prepare_request(client, reply.clone(), move |backend| {
                    Ok(PreparedRequest::Acquire(Box::new(request.prepare(
                        backend,
                        &paths.config,
                        targets,
                    )?)))
                })
                .map_err(public_error)
            }),
            "gate.poll" => {
                if let Some(record) = self.gate_poll_target(client) {
                    self.prepare_request(client, reply.clone(), move |backend| {
                        let verified = verify(backend, &record).ok().map(|()| record);
                        Ok(PreparedRequest::Poll(verified))
                    })
                    .map_err(public_error)
                } else {
                    let _ = reply.send(self.finish_request(client, PreparedRequest::Poll(None)));
                    Ok(())
                }
            }
            "exec.prepare" => parse(params).and_then(|request: ExecPrepare| {
                // B5: probe/config/sample/evidence I/O runs on the
                // Lifecycle lane; claim+record stay on the scheduler.
                let backend = self.backend.clone();
                let config_path = self.paths.config.clone();
                let state_path = self.paths.state.clone();
                let reply = reply.clone();
                self.workers
                    .submit(
                        Box::new(move |_| {
                            let result = (|| {
                                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                                    return Err(RpcError::timeout());
                                }
                                prepare_exec(&*backend, &config_path, &state_path, &request)
                            })();
                            Completion::ExecPrepare {
                                peer_pid,
                                request: Box::new(request),
                                reply,
                                deadline,
                                prepared: result.map(Box::new),
                            }
                        }),
                        Lane::Lifecycle,
                    )
                    .map_err(public_error)
            }),
            _ => {
                let _ = reply.send(self.handle_with_fds(client, method, params, fds, peer_pid));
                return;
            }
        };
        if let Err(err) = result {
            let _ = reply.send(Err(err));
        }
    }

    pub(crate) fn prepare_request(
        &mut self,
        client: u64,
        reply: Responder,
        prepare: impl FnOnce(&B) -> Result<PreparedRequest> + Send + 'static,
    ) -> Result<()> {
        self.submit_control(
            client,
            Box::new(move |backend| Completion::Request(client, reply, prepare(backend))),
        )
    }

    pub(crate) fn finish_request(&mut self, client: u64, request: PreparedRequest) -> Response {
        let result = match request {
            PreparedRequest::Attach(record, command, tty) => self
                .check_current_ownership(&record)
                .map(|_| Reply::Attach(command, tty)),
            PreparedRequest::Hook(record, kind) => self
                .hook(&record, &kind)
                .map(|()| Reply::Value(json!({"ok": true}))),
            PreparedRequest::Acquire(request) => self.acquire(client, *request).map(Reply::Value),
            PreparedRequest::Poll(verified) => self.poll_gate(client, verified).map(Reply::Value),
        };
        result.map_err(public_error)
    }
}
