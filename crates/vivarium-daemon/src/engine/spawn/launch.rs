//! Worker start + supervisor launch + reply values.

use super::*;

impl<B: super::super::Backend> Engine<B> {
    /// `worker.start`: DaemonSpawn launch (ARCH §2.4/§2.5). Stdio
    /// fds arrive attached to this request; PTY mode creates the
    /// pty here and returns the master on the reply.
    pub(crate) fn worker_start(
        &mut self,
        client: u64,
        params: Value,
        fds: Vec<OwnedFd>,
        peer_pid: Option<u32>,
    ) -> Result<Reply, RpcError> {
        let request: WorkerStart =
            serde_json::from_value(params).map_err(|_| RpcError::invalid())?;
        // B2: bind the asserted pid to the socket peer when known.
        if let Some(peer) = peer_pid {
            if peer != request.pid {
                return Err(RpcError::invalid());
            }
        }
        if request.idempotency_key.is_empty()
            || request.idempotency_key.len() > MAX_IDEMPOTENCY_KEY_LEN
        {
            return Err(RpcError::invalid());
        }
        let io_mode = match request.io_mode.as_str() {
            "pty" => IoMode::Tty,
            "stdio" => IoMode::Stdio,
            _ => return Err(RpcError::invalid()),
        };
        ExecutionMode::new(Placement::Standalone, LaunchKindModel::DaemonSpawn, io_mode)
            .map_err(|_| RpcError::invalid())?;
        let (stdin_fd, stdout_fd, stderr_fd) = match request.io_mode.as_str() {
            "stdio" => {
                if fds.len() != 3 {
                    return Err(RpcError::invalid());
                }
                let mut iter = fds.into_iter();
                (
                    Some(iter.next().unwrap()),
                    Some(iter.next().unwrap()),
                    Some(iter.next().unwrap()),
                )
            }
            _ => {
                if !fds.is_empty() {
                    return Err(RpcError::invalid());
                }
                (None, None, None)
            }
        };
        // Resolve argv (provider cmd when the caller sent none) and
        // validate every element is well-formed hex before probing.
        let early_config =
            load_config(&self.paths.config, Some(&request.worktree)).map_err(public_error)?;
        let argv_hex = if request.argv_hex.is_empty() {
            let provider = early_config
                .agents
                .get(&request.agent)
                .ok_or_else(|| RpcError::domain("unknown agent for daemon spawn"))?;
            vec![hex_encode(provider.cmd.as_bytes())]
        } else {
            request.argv_hex.clone()
        };
        for item in &argv_hex {
            hex_decode(item)?;
        }
        let program = argv_hex
            .first()
            .map(|first| String::from_utf8_lossy(&hex_decode(first).unwrap()).into_owned())
            .unwrap_or_default();
        if program.is_empty() {
            return Err(RpcError::invalid());
        }
        if let Some(code) = self.backend.exec_refusal(request.pid, &program) {
            return Err(RpcError::with_data(
                RpcErrorCode::PlacementRefused.code(),
                format!("{code}: {}", exec_refusal_detail(code)),
                json!({"code": code}),
            ));
        }
        let now = chrono::Utc::now().timestamp();
        // Admission (PM F8): the SAME path `run` uses —
        // submit_admission -> Admission::submit/decide (formula, H,
        // pressure-blocked, fail-closed). Spawn only after Admitted,
        // with the reservation counted in the ledger (decide inserts
        // it) before any process starts; otherwise the request
        // queues like `run` (tick recheck promotes it).
        // D96: same estimator path as `run` (history quantile when
        // no manual reserve is configured).
        let spawn_signature = {
            let argv_strings: Vec<String> = argv_hex
                .iter()
                .map(|hex| String::from_utf8_lossy(&hex_decode(hex).unwrap()).into_owned())
                .collect();
            vivarium_core::history::CommandSignature::new(&request.worktree, &argv_strings)
        };
        let reserve = match early_config
            .agents
            .get(&request.agent)
            .and_then(|provider| provider.memory_reserve_mb)
        {
            Some(mb) => mb * vivarium_core::MIB,
            None => self
                .estimate(&spawn_signature, early_config.admission)
                .map_err(public_error)?,
        };
        let reserve = early_config
            .admission
            .floor_bytes(reserve)
            .max(vivarium_core::MIB);
        // D3: requested hard limits travel with the pending launch
        // and are applied to the supervisor scope before GO.
        let mut limits = super::super::admission::requested_limits(
            &early_config,
            &request.agent,
            self.backend.platform().cpu_cores(),
        )
        .map_err(public_error)?;
        // R2 parity with run: swap capped at 0 alongside a max.
        if limits.memory_max_bytes.is_some() && self.caps.delegated_memory && self.caps.swap {
            limits.memory_swap_max_bytes = Some(0);
        }
        limits.ensure_covers(reserve)?;
        let sample = self.sample_admission_memory();
        let memory = self.admission.check_memory(&sample, Some(reserve));
        if memory.exceeds_capacity(reserve) {
            return Err(RpcError::with_data(
                RpcErrorCode::Capacity.code(),
                format!("capacity: {}", memory.capacity_diagnostic()),
                json!({"code": "capacity"}),
            ));
        }
        let candidate = vivarium_sys::random_hex_bytes(6)
            .map_err(|_| anyhow::anyhow!("cannot generate random bytes"))
            .map_err(public_error)?;
        let mut agent_id = candidate.clone();
        let lease_token = vivarium_sys::random_hex_bytes(16)
            .map_err(|_| anyhow::anyhow!("cannot generate random bytes"))
            .map_err(public_error)?;
        let hash_extra = format!("daemon_spawn:{}:{}", request.io_mode, program);
        let mut params_hash =
            super::super::exec_params_hash(&request.agent, &request.worktree, request.pid, reserve);
        params_hash = format!("{params_hash}:{hash_extra}");
        let created = self
            .store
            .create_reservation(
                crate::store::NewReservation {
                    id: Some(format!("spawn-{candidate}")),
                    reserved_bytes: reserve,
                    ttl_s: Some(crate::store::RESERVATION_TTL_DEFAULT_S),
                    lease_token_hash: Some(lease_token.clone()),
                    idempotency_key: Some(request.idempotency_key.clone()),
                    params_hash: Some(params_hash),
                },
                now,
            )
            .map_err(super::super::reservation_rpc)?;
        let current = self
            .store
            .reservation(&created.id)
            .map_err(super::super::reservation_rpc)?
            .ok_or_else(|| RpcError::domain("spawn reservation vanished"))?;
        if let Some(original) = current.id.strip_prefix("spawn-") {
            agent_id = original.to_owned();
        }
        let agent = AgentId(agent_id.clone());
        let worker_id = current.id.clone();
        if current.state != vivarium_core::runtime_model::ReservationState::Queued {
            // Idempotent retry: report the existing worker; the
            // retried stdio fds are dropped (originals already
            // belong to the running supervisor / pending launch).
            drop((stdin_fd, stdout_fd, stderr_fd));
            let worker = self.spawn_worker_or_recover(&worker_id, &agent)?;
            let (value, reply_fds) = self.spawn_reply(&worker);
            return Ok(if reply_fds.is_empty() {
                Reply::Value(value)
            } else {
                Reply::ValueWithFds(value, reply_fds)
            });
        }
        let job_id = agent.clone();
        let decision = self
            .admission
            .submit(
                Job {
                    id: job_id.clone(),
                    priority: Priority::Interactive,
                    expected_peak_bytes: Some(reserve),
                },
                sample,
            )
            .map_err(|err| RpcError::domain(err.to_string()))?;
        if !decision.admitted() {
            // Queued like `run`: no process starts; tick promotion
            // (reconcile_spawns -> recheck) launches exactly once.
            let pending = PendingSpawn {
                request,
                argv_hex,
                slice_name: self.startup_slice.clone(),
                limits,
                stdin_fd,
                stdout_fd,
                stderr_fd,
            };
            let hold_s = pending
                .request
                .pty_hold_s
                .unwrap_or(PTY_HOLD_DEFAULT_S)
                .min(3600);
            let worker = SpawnWorker {
                worker_id: worker_id.clone(),
                agent: agent.clone(),
                generation: current.generation,
                lease_token: lease_token.clone(),
                slot_dir: slot_dir_for(&self.paths.runtime, &agent_id),
                boot_id: String::new(),
                supervisor_pid: 0,
                supervisor_ticks: 0,
                cgroup_rel: String::new(),
                io_mode: pending.request.io_mode.clone(),
                child: None,
                workload_pid: None,
                workload_ticks: None,
                master: None,
                attached: Some(client),
                detached_at: None,
                hold_s,
                hangup_done: false,
                stop_phase: 0,
                term_at: None,
                finished: false,
                pending: Some(pending),
                signature: String::new(),
            };
            let value = spawn_value(&worker);
            self.spawns.insert(worker_id.clone(), worker);
            self.spawn_attachments.insert(client, worker_id);
            return Ok(Reply::Value(value));
        }
        // Admitted: ledger entry inserted by decide(); claim the
        // persisted reservation, then launch exactly once.
        let claimed = match self.claim_spawn_reservation(&current.id, &lease_token, now) {
            Ok(claimed) => claimed,
            Err(err) => {
                self.admission.finish(&job_id);
                return Err(err);
            }
        };
        let result = self.launch_spawn(
            &agent,
            &worker_id,
            claimed.generation,
            lease_token.clone(),
            &request,
            &argv_hex,
            &self.startup_slice,
            stdin_fd,
            stdout_fd,
            stderr_fd,
            &limits,
        );
        match result {
            Ok((mut worker, reply_fds)) => {
                worker.attached = Some(client);
                let value = spawn_value(&worker);
                self.spawns.insert(worker_id.clone(), worker);
                self.spawn_attachments.insert(client, worker_id);
                Ok(if reply_fds.is_empty() {
                    Reply::Value(value)
                } else {
                    Reply::ValueWithFds(value, reply_fds)
                })
            }
            Err(err) => {
                self.admission.finish(&job_id);
                let _ = self.store.fail_reservation(
                    &worker_id,
                    Some(claimed.generation),
                    now,
                    Some("daemon spawn failed".into()),
                );
                Err(err)
            }
        }
    }

    /// fit + claim the persisted spawn reservation (Queued ->
    /// Reserved -> Starting), never adding a second R_i (A-4).
    pub(crate) fn claim_spawn_reservation(
        &mut self,
        worker_id: &str,
        lease_token: &str,
        now: i64,
    ) -> Result<crate::store::ReservationRecord, RpcError> {
        let current = self
            .store
            .reservation(worker_id)
            .map_err(super::super::reservation_rpc)?
            .ok_or_else(|| RpcError::domain("spawn reservation vanished"))?;
        let fitted = self
            .store
            .fit_reservation(worker_id, Some(current.generation), now)
            .map_err(super::super::reservation_rpc)?;
        self.store
            .claim_reservation(worker_id, Some(lease_token), Some(fitted.generation), now)
            .map_err(super::super::reservation_rpc)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn launch_spawn(
        &self,
        agent: &AgentId,
        worker_id: &str,
        generation: i64,
        lease_token: String,
        request: &WorkerStart,
        argv_hex: &[String],
        slice_name: &str,
        stdin_fd: Option<OwnedFd>,
        stdout_fd: Option<OwnedFd>,
        stderr_fd: Option<OwnedFd>,
        limits: &super::super::admission::RequestedLimits,
    ) -> Result<(SpawnWorker, Vec<OwnedFd>), RpcError> {
        let nonce = vivarium_sys::random_hex_bytes(32)
            .map_err(|_| anyhow::anyhow!("cannot generate random bytes"))
            .map_err(public_error)?;
        let boot_id = vivarium_sys::ownership::boot_id().map_err(|e| public_error(e.into()))?;
        let slot_dir = slot_dir_for(&self.paths.runtime, &agent.0);
        let _ = std::fs::remove_dir_all(&slot_dir);
        std::fs::create_dir_all(&slot_dir)
            .map_err(|_| RpcError::domain("cannot create spawn slot"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&slot_dir, std::fs::Permissions::from_mode(0o700));
        }
        let pty = request.io_mode == "pty";
        let (master_file, slave_file) = if pty {
            let (master, slave) =
                vivarium_sys::spawn::openpty().map_err(|e| public_error(e.into()))?;
            let rows = request.rows.unwrap_or(24);
            let cols = request.cols.unwrap_or(80);
            let _ = vivarium_sys::spawn::set_window_size(master.as_raw_fd(), rows, cols);
            (Some(master), Some(slave))
        } else {
            (None, None)
        };
        let spec = SpawnSpec {
            generation: generation as u64,
            boot_id: boot_id.clone(),
            argv_hex: argv_hex.to_vec(),
            cwd: request.worktree.to_string_lossy().into_owned(),
            env_hex: request.env_hex.clone(),
            mode: request.io_mode.clone(),
            rows: request.rows.unwrap_or(24),
            cols: request.cols.unwrap_or(80),
            owner_nonce: nonce.clone(),
            agent_id: agent.0.clone(),
        };
        write_json_file(&slot_dir.join(vivarium_sys::spawn::SPEC_FILE), &spec)?;

        let unit = vivarium_sys::tmux::unit(agent);
        let supervisor = self.backend.supervisor_program();
        let no_expand = vivarium_sys::systemd_run_no_expand_supported();
        let mut argv: Vec<std::ffi::OsString> = vec![
            "--user".into(),
            "--scope".into(),
            "--collect".into(),
            format!("--slice={slice_name}").into(),
            "--property=Delegate=yes".into(),
            "--unit".into(),
            unit.into(),
            format!("--setenv=VIVARIUM_OWNER_NONCE={nonce}").into(),
            format!("--setenv=VIVARIUM_AGENT_ID={}", agent.0).into(),
        ];
        if let Some(max) = limits.memory_max_bytes {
            argv.push(format!("--property=MemoryMax={max}").into());
        }
        if let Some(swap) = limits.memory_swap_max_bytes {
            argv.push(format!("--property=MemorySwapMax={swap}").into());
        }
        if let Some((quota, period)) = limits.cpu_max {
            argv.push(
                format!(
                    "--property=CPUQuota={}",
                    vivarium_sys::cgroup::cpu_quota_percent(quota, period)
                )
                .into(),
            );
            argv.push(format!("--property=CPUQuotaPeriodSec={period}us").into());
        }
        if let Some(weight) = limits.cpu_weight {
            argv.push(format!("--property=CPUWeight={weight}").into());
        }
        if no_expand {
            argv.push("--expand-environment=no".into());
        }
        argv.push("--".into());
        argv.push(vivarium_sys::systemd_run_escape_arg(
            supervisor.as_os_str(),
            no_expand,
        ));
        argv.push("--vivarium-supervise".into());
        argv.push(vivarium_sys::systemd_run_escape_arg(
            slot_dir.as_os_str(),
            no_expand,
        ));
        let mut command = Command::new("systemd-run");
        command.args(&argv).current_dir(&request.worktree);
        if pty {
            let slave = slave_file.expect("pty slave");
            let slave_clone = || {
                slave
                    .try_clone()
                    .map(Stdio::from)
                    .map_err(|_| RpcError::domain("pty slave clone"))
            };
            command
                .stdin(slave_clone()?)
                .stdout(slave_clone()?)
                .stderr(Stdio::from(slave));
            let master_fd = master_file.as_ref().unwrap().as_raw_fd();
            // SAFETY: dup2 in the forked child is async-signal-safe;
            // fd 3 carries the master to the supervisor (R-6).
            unsafe {
                command.pre_exec(move || {
                    if libc::dup2(master_fd, 3) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        } else {
            command
                .stdin(Stdio::from(File::from(stdin_fd.unwrap())))
                .stdout(Stdio::from(File::from(stdout_fd.unwrap())))
                .stderr(Stdio::from(File::from(stderr_fd.unwrap())));
        }
        let mut child = command
            .spawn()
            .map_err(|_| RpcError::domain("cannot start supervisor"))?;

        // READY handshake with positive identity evidence (S-1/S-2):
        // pid/ticks + boot + self-reported cgroup == /proc truth +
        // owner nonce in the supervisor environment.
        let ready = match wait_ready(&slot_dir) {
            Ok(ready) => ready,
            Err(err) => {
                let _ = child.kill();
                return Err(err);
            }
        };
        let cgroup_rel = match verify_supervisor(&ready, &nonce, &boot_id) {
            Ok(cgroup) => cgroup,
            Err(err) => {
                let _ = child.kill();
                return Err(err);
            }
        };
        let inode = vivarium_sys::cgroup::inode_of(&cgroup_rel);
        // D3 read-back (fail-closed): the kernel limits in the
        // verified scope must equal the requested ones before GO;
        // the workload has not executed yet at this point.
        let limits_dir = vivarium_sys::cgroup::absolute(&cgroup_rel)
            .ok_or_else(|| RpcError::domain("spawn scope cgroup path invalid"))?;
        if let Err(err) = vivarium_sys::cgroup::limits_match(
            &limits_dir,
            limits.memory_max_bytes,
            None,
            limits.memory_swap_max_bytes,
            limits.cpu_max,
            limits.cpu_weight,
        ) {
            let _ = child.kill();
            return Err(RpcError::domain(format!(
                "spawn scope limits not applied: {err}"
            )));
        }
        let spawn_signature = {
            let argv_strings: Vec<String> = argv_hex
                .iter()
                .map(|hex| String::from_utf8_lossy(&hex_decode(hex).unwrap()).into_owned())
                .collect();
            let signature =
                vivarium_core::history::CommandSignature::new(&request.worktree, &argv_strings);
            super::super::signature_string(&signature).map_err(public_error)?
        };
        self.store
            .record_supervised_ownership(
                agent,
                generation,
                &nonce,
                &boot_id,
                ready.pid,
                ready.ticks,
                &cgroup_rel,
                inode,
                &request.agent,
                &spawn_signature,
            )
            .map_err(public_error)?;
        let go = Go {
            generation: generation as u64,
            boot_id: boot_id.clone(),
            supervisor_pid: ready.pid,
            supervisor_ticks: ready.ticks,
        };
        write_json_file(&slot_dir.join(vivarium_sys::spawn::GO_FILE), &go).inspect_err(|_| {
            let _ = child.kill();
        })?;
        let (workload_pid, workload_ticks) = wait_started(&slot_dir);
        let worker = SpawnWorker {
            worker_id: worker_id.to_owned(),
            agent: agent.clone(),
            generation,
            lease_token,
            slot_dir: slot_dir.clone(),
            boot_id,
            supervisor_pid: ready.pid,
            supervisor_ticks: ready.ticks,
            cgroup_rel,
            io_mode: request.io_mode.clone(),
            child: Some(child),
            workload_pid,
            workload_ticks,
            master: master_file,
            attached: None,
            detached_at: None,
            hold_s: request.pty_hold_s.unwrap_or(PTY_HOLD_DEFAULT_S).min(3600),
            hangup_done: false,
            stop_phase: 0,
            term_at: None,
            finished: false,
            pending: None,
            signature: spawn_signature,
        };
        let reply_fds = if pty {
            match worker.master.as_ref() {
                Some(master) => master
                    .try_clone()
                    .map(|dup| vec![OwnedFd::from(dup)])
                    .unwrap_or_default(),
                None => Vec::new(),
            }
        } else {
            Vec::new()
        };
        Ok((worker, reply_fds))
    }

    pub(crate) fn spawn_reply(&self, worker: &SpawnWorker) -> (Value, Vec<OwnedFd>) {
        let fds = if worker.io_mode == "pty" {
            match worker.master.as_ref() {
                Some(master) => master
                    .try_clone()
                    .map(|dup| vec![OwnedFd::from(dup)])
                    .unwrap_or_default(),
                None => Vec::new(),
            }
        } else {
            Vec::new()
        };
        (spawn_value(worker), fds)
    }
}
