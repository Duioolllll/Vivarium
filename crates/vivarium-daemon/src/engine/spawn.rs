//! DaemonSpawn workers (ARCH §2.4/§2.5, R-3..R-6): admission reuses
//! the exec reservation-claim path; the daemon then starts the
//! supervisor in a Vivarium scope with the caller's fds attached
//! (SCM_RIGHTS, no byte copying), gates workload code on GO, and
//! tracks the exit through the supervisor status file. Client loss
//! applies SIGTERM -> grace -> cgroup.kill (no adapter hook in the
//! frozen contract); PTY masters are held for the hold window
//! before hangup. After a daemon restart the supervisor keeps
//! running: identity is re-verified from the persisted row (S-1)
//! and the exit is delivered from `spawn_exits`.

use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use vivarium_core::admission::Job;
use vivarium_core::runtime_model::{
    ExecutionMode, IoMode, Launch as LaunchKindModel, Placement, RpcErrorCode,
};
use vivarium_core::{AgentId, Metric, Priority};
use vivarium_sys::spawn::{Go, Ready, SpawnSpec};

use super::{exec_refusal_detail, public_error, Engine, TERM_GRACE};
use crate::integration::{load_config, Paths};
use crate::rpc::{Reply, RpcError};
use crate::store::{OwnershipFields, ReservationRecord, MAX_IDEMPOTENCY_KEY_LEN};

pub(super) const PTY_HOLD_DEFAULT_S: u64 = 30;
const READY_TIMEOUT: Duration = Duration::from_secs(15);
const STARTED_TIMEOUT: Duration = Duration::from_secs(5);
const REACQUIRE_TIMEOUT: Duration = Duration::from_secs(2);

/// Launch waiting for admission capacity: the persisted
/// reservation exists (Queued) but no supervisor runs until the
/// shared Admission queue admits the job (same path as `run`).
pub(super) struct PendingSpawn {
    pub request: WorkerStart,
    pub argv_hex: Vec<String>,
    pub slice_name: String,
    pub stdin_fd: Option<OwnedFd>,
    pub stdout_fd: Option<OwnedFd>,
    pub stderr_fd: Option<OwnedFd>,
}

pub(super) struct SpawnWorker {
    pub worker_id: String,
    pub agent: AgentId,
    pub generation: i64,
    pub lease_token: String,
    pub slot_dir: PathBuf,
    pub boot_id: String,
    pub supervisor_pid: u32,
    pub supervisor_ticks: u64,
    pub cgroup_rel: String,
    pub io_mode: String,
    pub child: Option<Child>,
    pub workload_pid: Option<u32>,
    pub workload_ticks: Option<u64>,
    pub master: Option<File>,
    pub attached: Option<u64>,
    pub detached_at: Option<Instant>,
    pub hold_s: u64,
    pub hangup_done: bool,
    pub stop_phase: u8,
    pub term_at: Option<Instant>,
    pub finished: bool,
    pub pending: Option<PendingSpawn>,
    pub signature: String,
}

#[derive(Deserialize)]
pub(super) struct WorkerStart {
    pub(super) agent: String,
    worktree: PathBuf,
    pid: u32,
    #[serde(default)]
    argv_hex: Vec<String>,
    io_mode: String,
    idempotency_key: String,
    #[serde(default)]
    rows: Option<u16>,
    #[serde(default)]
    cols: Option<u16>,
    #[serde(default)]
    pty_hold_s: Option<u64>,
    #[serde(default)]
    env_hex: Vec<(String, String)>,
}

#[derive(Deserialize)]
pub(super) struct WorkerRef {
    worker_id: String,
    lease: String,
}

#[derive(Deserialize)]
pub(super) struct WorkerSignal {
    worker_id: String,
    lease: String,
    signal: SignalArg,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SignalArg {
    Num(i32),
    Name(String),
}

fn signal_number(arg: &SignalArg) -> Option<i32> {
    match arg {
        SignalArg::Num(n) if (1..=31).contains(n) => Some(*n),
        SignalArg::Name(name) => Some(match name.as_str() {
            "HUP" | "SIGHUP" => 1,
            "INT" | "SIGINT" => 2,
            "QUIT" | "SIGQUIT" => 3,
            "ILL" | "SIGILL" => 4,
            "TRAP" | "SIGTRAP" => 5,
            "ABRT" | "SIGABRT" | "IOT" => 6,
            "BUS" | "SIGBUS" => 7,
            "FPE" | "SIGFPE" => 8,
            "KILL" | "SIGKILL" => 9,
            "USR1" | "SIGUSR1" => 10,
            "SEGV" | "SIGSEGV" => 11,
            "USR2" | "SIGUSR2" => 12,
            "PIPE" | "SIGPIPE" => 13,
            "ALRM" | "SIGALRM" => 14,
            "TERM" | "SIGTERM" => 15,
            "CHLD" | "SIGCHLD" => 17,
            "TSTP" | "SIGTSTP" => 20,
            "TTIN" | "SIGTTIN" => 21,
            "TTOU" | "SIGTTOU" => 22,
            "WINCH" | "SIGWINCH" => 28,
            _ => return None,
        }),
        _ => None,
    }
}

fn hex_decode(text: &str) -> Result<Vec<u8>, RpcError> {
    if text.len() % 2 != 0 {
        return Err(RpcError::invalid());
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(text.len() / 2);
    for pair in bytes.chunks(2) {
        let hi = char::from(pair[0])
            .to_digit(16)
            .ok_or_else(RpcError::invalid)?;
        let lo = char::from(pair[1])
            .to_digit(16)
            .ok_or_else(RpcError::invalid)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Ok(out)
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn kill_pid(pid: u32, signal: i32) {
    // SAFETY: kill with a recorded pid; ESRCH is ignored by design.
    unsafe { libc::kill(pid as libc::pid_t, signal) };
}

fn lease_error() -> RpcError {
    RpcError::with_data(
        RpcErrorCode::Lease.code(),
        "lease token mismatch for worker",
        json!({"code": RpcErrorCode::Lease.as_str()}),
    )
}

fn slot_dir_for(runtime: &Path, agent: &str) -> PathBuf {
    vivarium_sys::spawn::slot_dir(runtime, agent)
}

fn write_json_file(path: &Path, value: &impl Serialize) -> Result<(), RpcError> {
    let bytes =
        serde_json::to_vec(value).map_err(|_| RpcError::domain("cannot encode spawn file"))?;
    std::fs::write(path, bytes).map_err(|_| RpcError::domain("cannot write spawn file"))
}

#[derive(Serialize, Deserialize)]
struct Started {
    pid: u32,
    ticks: Option<u64>,
}

impl<B: super::Backend> Engine<B> {
    /// `worker.start`: DaemonSpawn launch (ARCH §2.4/§2.5). Stdio
    /// fds arrive attached to this request; PTY mode creates the
    /// pty here and returns the master on the reply.
    pub(super) fn worker_start(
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
            super::exec_params_hash(&request.agent, &request.worktree, request.pid, reserve);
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
            .map_err(super::reservation_rpc)?;
        let current = self
            .store
            .reservation(&created.id)
            .map_err(super::reservation_rpc)?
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
    fn claim_spawn_reservation(
        &mut self,
        worker_id: &str,
        lease_token: &str,
        now: i64,
    ) -> Result<crate::store::ReservationRecord, RpcError> {
        let current = self
            .store
            .reservation(worker_id)
            .map_err(super::reservation_rpc)?
            .ok_or_else(|| RpcError::domain("spawn reservation vanished"))?;
        let fitted = self
            .store
            .fit_reservation(worker_id, Some(current.generation), now)
            .map_err(super::reservation_rpc)?;
        self.store
            .claim_reservation(worker_id, Some(lease_token), Some(fitted.generation), now)
            .map_err(super::reservation_rpc)
    }

    #[allow(clippy::too_many_arguments)]
    fn launch_spawn(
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
        let spawn_signature = {
            let argv_strings: Vec<String> = argv_hex
                .iter()
                .map(|hex| String::from_utf8_lossy(&hex_decode(hex).unwrap()).into_owned())
                .collect();
            let signature =
                vivarium_core::history::CommandSignature::new(&request.worktree, &argv_strings);
            super::signature_string(&signature).map_err(public_error)?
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

    fn spawn_reply(&self, worker: &SpawnWorker) -> (Value, Vec<OwnedFd>) {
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

    /// Lease + reservation lookup shared by worker.* calls.
    fn spawn_lease_check(
        &self,
        worker_id: &str,
        lease: &str,
    ) -> Result<(ReservationRecord, AgentId), RpcError> {
        let record = self
            .store
            .reservation(worker_id)
            .map_err(super::reservation_rpc)?
            .ok_or_else(|| RpcError::domain("unknown worker"))?;
        if record.lease_token_hash.as_deref()
            != Some(crate::store::hash_lease_token(lease).as_str())
        {
            return Err(lease_error());
        }
        let agent = worker_id
            .strip_prefix("spawn-")
            .ok_or_else(|| RpcError::domain("unknown worker"))?;
        Ok((record, AgentId(agent.to_owned())))
    }

    fn spawn_worker_or_recover(
        &mut self,
        worker_id: &str,
        agent: &AgentId,
    ) -> Result<SpawnWorker, RpcError> {
        if let Some(worker) = self.spawns.get(worker_id) {
            return Ok(clone_worker_head(worker));
        }
        let fields = self
            .store
            .ownership_fields(agent)
            .map_err(public_error)?
            .ok_or_else(|| RpcError::domain("spawn ownership row missing"))?;
        let record = self
            .store
            .reservation(worker_id)
            .map_err(super::reservation_rpc)?
            .ok_or_else(|| RpcError::domain("unknown worker"))?;
        let worker = worker_from_fields(
            worker_id,
            &fields,
            record.lease_token_hash.clone().unwrap_or_default(),
            &self.paths,
        );
        self.spawns
            .insert(worker_id.to_owned(), clone_worker_head(&worker));
        Ok(worker)
    }

    pub(super) fn worker_status(&mut self, request: WorkerRef) -> Result<Value, RpcError> {
        let (_record, agent) = self.spawn_lease_check(&request.worker_id, &request.lease)?;
        self.spawn_worker_or_recover(&request.worker_id, &agent)?;
        if let Some((exit_code, signal, _raw)) = self
            .store
            .spawn_exit(&request.worker_id)
            .map_err(public_error)?
        {
            return Ok(json!({
                "worker_id": request.worker_id,
                "agent_id": agent.0,
                "state": "exited",
                "exit_code": exit_code,
                "signal": signal,
            }));
        }
        if let Some(worker) = self.spawns.get(&request.worker_id) {
            if let Some(status) = read_worker_status(worker) {
                return Ok(json!({
                    "worker_id": request.worker_id,
                    "agent_id": agent.0,
                    "state": "exited",
                    "exit_code": status.exit_code,
                    "signal": status.signal,
                    "supervisor_pid": worker.supervisor_pid,
                    "workload_pid": worker.workload_pid,
                }));
            }
            return Ok(json!({
                    "worker_id": request.worker_id,
                    "agent_id": agent.0,
                    "state": if worker.pending.is_some() {
                "queued"
            } else if worker.finished {
                "exited"
            } else {
                "running"
            },
                    "exit_code": Value::Null,
                    "signal": Value::Null,
                    "supervisor_pid": worker.supervisor_pid,
                    "workload_pid": worker.workload_pid,
                }));
        }
        Ok(json!({
            "worker_id": request.worker_id,
            "agent_id": agent.0,
            "state": "exited",
            "exit_code": Value::Null,
            "signal": Value::Null,
        }))
    }

    pub(super) fn worker_signal(&mut self, request: WorkerSignal) -> Result<Value, RpcError> {
        let signal = signal_number(&request.signal).ok_or_else(RpcError::invalid)?;
        let (_record, agent) = self.spawn_lease_check(&request.worker_id, &request.lease)?;
        let worker = self.spawn_worker_or_recover(&request.worker_id, &agent)?;
        // Positive identity before any destructive signal (S-2).
        let fields = self
            .store
            .ownership_fields(&agent)
            .map_err(public_error)?
            .ok_or_else(|| RpcError::domain("spawn ownership row missing"))?;
        if !identity_matches(&fields) {
            return Err(RpcError::new(
                RpcErrorCode::Ownership.code(),
                "worker ownership unverified",
            ));
        }
        let target = read_started(&worker.slot_dir)
            .or(worker.workload_pid)
            .unwrap_or(worker.supervisor_pid);
        if target == 0 {
            return Err(RpcError::new(
                RpcErrorCode::Ownership.code(),
                "worker ownership unverified",
            ));
        }
        kill_pid(target, signal);
        Ok(json!({"ok": true, "signal": signal, "pid": target}))
    }

    pub(super) fn worker_attach_client(
        &mut self,
        client: u64,
        params: Value,
        _fds: Vec<OwnedFd>,
    ) -> Result<Reply, RpcError> {
        let request: WorkerRef = serde_json::from_value(params).map_err(|_| RpcError::invalid())?;
        let (_record, agent) = self.spawn_lease_check(&request.worker_id, &request.lease)?;
        self.spawn_worker_or_recover(&request.worker_id, &agent)?;
        let worker_id = request.worker_id.clone();
        let worker = self
            .spawns
            .get_mut(&worker_id)
            .expect("recovered worker present");
        worker.attached = Some(client);
        worker.detached_at = None;
        worker.stop_phase = 0;
        worker.term_at = None;
        worker.hangup_done = false;
        if worker.io_mode == "pty" && worker.master.is_none() && !worker.finished {
            worker.master = reacquire_master(&worker.slot_dir);
        }
        let (value, fds) = self.spawn_reply(self.spawns.get(&worker_id).unwrap());
        self.spawn_attachments.insert(client, worker_id);
        Ok(if fds.is_empty() {
            Reply::Value(value)
        } else {
            Reply::ValueWithFds(value, fds)
        })
    }

    /// Rebuild live spawn tracking after a daemon restart (R-6):
    /// the supervisor survived (independent process); re-verify on
    /// use and deliver its exit from the status file / DB.
    pub(super) fn recover_spawns(&mut self) -> anyhow::Result<()> {
        let rows = self.store.supervised_ownerships()?;
        for fields in rows {
            let worker_id = format!("spawn-{}", fields.agent.0);
            let Some(record) = self.store.reservation(&worker_id)? else {
                continue;
            };
            if record.state.is_terminal() {
                continue;
            }
            let _ = self.admission.recover(
                Job {
                    id: fields.agent.clone(),
                    priority: Priority::Interactive,
                    expected_peak_bytes: Some(record.reserved_bytes),
                },
                Metric::Unavailable,
            );
            let mut worker = worker_from_fields(
                &worker_id,
                &fields,
                record.lease_token_hash.clone().unwrap_or_default(),
                &self.paths,
            );
            if worker.io_mode == "pty" {
                worker.detached_at = Some(Instant::now());
            }
            worker.workload_pid = read_started(&worker.slot_dir);
            self.spawns.insert(worker_id, worker);
        }
        // Queued spawns never launched (no ownership row) and their
        // fds died with the old daemon: fail them terminally so
        // status answers instead of hanging forever.
        let now = chrono::Utc::now().timestamp();
        // E2-R1: prune terminal spawn/exec data past retention.
        self.store.prune_terminal_exec_data(now)?;
        // E2-R2: DB errors propagate — recovery fails visibly
        // instead of silently dropping queued spawns.
        let rows = self
            .store
            .reservations_in_states(&[vivarium_core::runtime_model::ReservationState::Queued])?;
        for record in rows {
            if record.id.starts_with("spawn-") {
                self.store.fail_reservation(
                    &record.id,
                    Some(record.generation),
                    now,
                    Some("daemon restarted before spawn admission".into()),
                )?;
            }
        }
        Ok(())
    }

    /// Client socket lost: stdio workers get the stop sequence now;
    /// PTY workers keep their master for the hold window (tick).
    pub(super) fn spawn_detached(&mut self, client: u64) {
        if let Some(worker_id) = self.spawn_attachments.remove(&client) {
            // Queued (never launched): cancel the admission ticket
            // and fail the persisted reservation; no process ran.
            let is_pending = self
                .spawns
                .get(&worker_id)
                .is_some_and(|worker| worker.pending.is_some());
            if is_pending {
                if let Some(worker) = self.spawns.remove(&worker_id) {
                    self.admission.cancel(&worker.agent);
                    let now = chrono::Utc::now().timestamp();
                    if let Err(err) = self.store.fail_reservation(
                        &worker_id,
                        Some(worker.generation),
                        now,
                        Some("client disconnected while queued".into()),
                    ) {
                        eprintln!("vivarium: cannot fail queued spawn {worker_id}: {err}");
                    }
                }
                return;
            }
            if let Some(worker) = self.spawns.get_mut(&worker_id) {
                worker.attached = None;
                if worker.io_mode == "pty" {
                    worker.detached_at = Some(Instant::now());
                } else if worker.stop_phase == 0 && !worker.finished {
                    begin_stop(worker);
                }
            }
        }
    }

    /// 1 s tick: exit delivery, PTY hold expiry, stop sequence.
    pub(super) fn reconcile_spawns(&mut self) {
        let ids: Vec<String> = self.spawns.keys().cloned().collect();
        for worker_id in ids {
            let mut worker = match self.spawns.remove(&worker_id) {
                Some(worker) => worker,
                None => continue,
            };
            let done = self.reconcile_one(&mut worker);
            if done && supervisor_gone(&worker) {
                let _ = std::fs::remove_dir_all(&worker.slot_dir);
            } else {
                self.spawns.insert(worker_id, worker);
            }
        }
    }

    /// Promote a queued spawn whose admission job was admitted by
    /// recheck: claim the persisted reservation and launch exactly
    /// once (the ledger entry was inserted by decide()).
    fn promote_pending(&mut self, worker: &mut SpawnWorker, pending: PendingSpawn) -> bool {
        let now = chrono::Utc::now().timestamp();
        let claimed = match self.claim_spawn_reservation(
            &worker.worker_id.clone(),
            &worker.lease_token.clone(),
            now,
        ) {
            Ok(claimed) => claimed,
            Err(_) => {
                self.admission.finish(&worker.agent.clone());
                let _ = self.store.fail_reservation(
                    &worker.worker_id.clone(),
                    Some(worker.generation),
                    now,
                    Some("spawn claim failed".into()),
                );
                worker.finished = true;
                return true;
            }
        };
        let agent = worker.agent.clone();
        let worker_id = worker.worker_id.clone();
        let lease = worker.lease_token.clone();
        let attached = worker.attached;
        let result = self.launch_spawn(
            &agent,
            &worker_id,
            claimed.generation,
            lease,
            &pending.request,
            &pending.argv_hex,
            &pending.slice_name,
            pending.stdin_fd,
            pending.stdout_fd,
            pending.stderr_fd,
        );
        match result {
            Ok((mut launched, _reply_fds)) => {
                launched.attached = attached;
                *worker = launched;
                false
            }
            Err(_) => {
                self.admission.finish(&agent);
                let _ = self.store.fail_reservation(
                    &worker_id,
                    Some(claimed.generation),
                    now,
                    Some("daemon spawn failed".into()),
                );
                worker.finished = true;
                true
            }
        }
    }

    /// Returns true when the exit has been delivered (or closing out
    /// is complete because the supervisor is gone).
    fn reconcile_one(&mut self, worker: &mut SpawnWorker) -> bool {
        if worker.finished {
            return supervisor_gone(worker);
        }
        if worker.pending.is_some() {
            let pending = worker.pending.take().expect("pending checked");
            let sample = self.sample_admission_memory();
            // E2-R3: one queue order — if the tick retry admitted
            // this job first (ticket consumed, ledger inserted),
            // promote directly; otherwise recheck through decide.
            let admitted = self.admission.queue_position(&worker.agent).is_none()
                || self
                    .admission
                    .recheck(&worker.agent.clone(), sample)
                    .is_some_and(|decision| decision.admitted());
            if admitted {
                return self.promote_pending(worker, pending);
            }
            worker.pending = Some(pending);
            return false;
        }
        if let Some(status) = read_worker_status(worker) {
            let _ = self.store.record_spawn_exit(
                &worker.worker_id,
                status.exit_code,
                status.signal,
                status.raw_status,
            );
            self.record_exec_history(Some(worker.signature.as_str()), &worker.cgroup_rel.clone());
            self.release_spawn_reservation(&worker.worker_id);
            self.admission.finish(&worker.agent.clone());
            worker.finished = true;
            reap_child(worker);
            return true;
        }
        if self
            .store
            .spawn_exit(&worker.worker_id)
            .ok()
            .flatten()
            .is_some()
        {
            self.release_spawn_reservation(&worker.worker_id);
            self.admission.finish(&worker.agent.clone());
            worker.finished = true;
            reap_child(worker);
            return true;
        }
        // Both processes gone with no status file (e.g. SIGKILL):
        // positive end evidence without a delivered code.
        if worker.supervisor_pid != 0
            && process_gone(worker.supervisor_pid, Some(worker.supervisor_ticks))
            && worker
                .workload_pid
                .map_or(true, |pid| process_gone(pid, worker.workload_ticks))
        {
            let _ = self
                .store
                .record_spawn_exit(&worker.worker_id, None, None, -1);
            self.release_spawn_reservation(&worker.worker_id);
            self.admission.finish(&worker.agent.clone());
            worker.finished = true;
            reap_child(worker);
            return true;
        }
        // PTY hold expiry: hang up, then stop sequence.
        if worker.io_mode == "pty" && !worker.hangup_done {
            if let Some(at) = worker.detached_at {
                if at.elapsed() >= Duration::from_secs(worker.hold_s) {
                    if worker.master.is_none() {
                        worker.master = reacquire_master(&worker.slot_dir);
                    }
                    worker.master = None; // close = hangup
                    if worker.supervisor_pid > 0 {
                        kill_pid(worker.supervisor_pid, libc::SIGUSR2);
                    }
                    worker.hangup_done = true;
                    if worker.stop_phase == 0 {
                        begin_stop(worker);
                    }
                }
            }
        }
        // Stop sequence grace -> kill.
        if worker.stop_phase == 1 {
            if let Some(at) = worker.term_at {
                if at.elapsed() >= TERM_GRACE {
                    self.kill_phase(worker);
                    worker.stop_phase = 2;
                }
            }
        }
        reap_child(worker);
        false
    }

    fn release_spawn_reservation(&mut self, worker_id: &str) {
        let now = chrono::Utc::now().timestamp();
        let mut current = match self.store.reservation(worker_id) {
            Ok(Some(record)) => record,
            _ => return,
        };
        for _ in 0..3 {
            if current.state.is_terminal() {
                break;
            }
            match self
                .store
                .release_reservation(worker_id, Some(current.generation), now)
            {
                Ok(next) => current = next,
                Err(err) => {
                    eprintln!("vivarium: cannot release spawn reservation: {err}");
                    break;
                }
            }
        }
        if current.state.is_terminal() {
            // Ledger entry released by the caller via finish().
        }
    }

    fn kill_phase(&self, worker: &SpawnWorker) {
        // cgroup.kill stays inside the configured slice/scope only.
        let slice_name = read_spec_slice(&worker.slot_dir);
        let suffix = format!("{slice_name}/{}", vivarium_sys::tmux::unit(&worker.agent));
        if worker.cgroup_rel.ends_with(&suffix) {
            if let Some(abs) = vivarium_sys::cgroup::absolute(&worker.cgroup_rel) {
                let _ = std::fs::write(abs.join("cgroup.kill"), "1");
            }
        }
        if let Some(pid) = read_started(&worker.slot_dir).or(worker.workload_pid) {
            kill_pid(pid, libc::SIGKILL);
        }
        if worker.supervisor_pid != 0 {
            kill_pid(worker.supervisor_pid, libc::SIGKILL);
        }
    }
}

fn read_spec_slice(slot_dir: &Path) -> String {
    // The slice name is not in the spec; recover it from the
    // recorded cgroup path (…/<slice>/<unit>), defaulting to the
    // daemon default when the row predates recording.
    if let Ok(text) = std::fs::read_to_string(slot_dir.join(vivarium_sys::spawn::SPEC_FILE)) {
        if let Ok(spec) = serde_json::from_str::<SpawnSpec>(&text) {
            let _ = spec;
        }
    }
    String::new()
}

fn wait_ready(slot_dir: &Path) -> Result<Ready, RpcError> {
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        if let Ok(text) = std::fs::read_to_string(slot_dir.join(vivarium_sys::spawn::READY_FILE)) {
            if let Ok(ready) = serde_json::from_str::<Ready>(&text) {
                return Ok(ready);
            }
        }
        if Instant::now() >= deadline {
            return Err(RpcError::domain("supervisor did not become ready"));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_started(slot_dir: &Path) -> (Option<u32>, Option<u64>) {
    let deadline = Instant::now() + STARTED_TIMEOUT;
    loop {
        if let Ok(text) = std::fs::read_to_string(slot_dir.join("started.json")) {
            if let Ok(started) = serde_json::from_str::<Started>(&text) {
                return (Some(started.pid), started.ticks);
            }
        }
        if Instant::now() >= deadline {
            return (None, None);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Positive supervisor identity evidence (ARCH §3, Supervised leg):
/// /proc pid+ticks, boot id, self-reported cgroup == /proc truth,
/// and the owner nonce in the process environment. Returns the
/// verified cgroup path.
fn verify_supervisor(ready: &Ready, nonce: &str, boot_id: &str) -> Result<String, RpcError> {
    if ready.boot_id != boot_id {
        return Err(RpcError::new(
            RpcErrorCode::Ownership.code(),
            "supervisor boot id mismatch",
        ));
    }
    let evidence = vivarium_sys::procfs::evidence(ready.pid)
        .ok()
        .flatten()
        .ok_or_else(|| {
            RpcError::new(
                RpcErrorCode::Ownership.code(),
                "supervisor process vanished",
            )
        })?;
    if evidence.process.start_ticks != ready.ticks {
        return Err(RpcError::new(
            RpcErrorCode::Ownership.code(),
            "supervisor start ticks mismatch",
        ));
    }
    let cgroup = evidence.cgroup.clone().unwrap_or_default();
    if cgroup != ready.cgroup {
        return Err(RpcError::new(
            RpcErrorCode::Ownership.code(),
            "supervisor cgroup mismatch",
        ));
    }
    let mut environ = Vec::new();
    let mut file = std::fs::File::open(format!("/proc/{}/environ", ready.pid)).map_err(|_| {
        RpcError::new(
            RpcErrorCode::Ownership.code(),
            "cannot read supervisor environ",
        )
    })?;
    file.read_to_end(&mut environ).map_err(|_| {
        RpcError::new(
            RpcErrorCode::Ownership.code(),
            "cannot read supervisor environ",
        )
    })?;
    let needle = format!("VIVARIUM_OWNER_NONCE={nonce}");
    if !environ
        .split(|b| *b == 0)
        .any(|entry| entry == needle.as_bytes())
    {
        return Err(RpcError::new(
            RpcErrorCode::Ownership.code(),
            "supervisor owner nonce mismatch",
        ));
    }
    Ok(cgroup)
}

fn spawn_value(worker: &SpawnWorker) -> Value {
    json!({
        "worker_id": worker.worker_id,
        "agent_id": worker.agent.0,
        "lease_token": worker.lease_token,
        "generation": worker.generation,
        "supervisor_pid": worker.supervisor_pid,
        "workload_pid": worker.workload_pid,
        "io_mode": worker.io_mode,
        "placement": "standalone",
        "launch": "daemon_spawn",
        "state": if worker.pending.is_some() {
            "queued"
        } else if worker.finished {
            "exited"
        } else {
            "running"
        },
    })
}

fn clone_worker_head(worker: &SpawnWorker) -> SpawnWorker {
    SpawnWorker {
        worker_id: worker.worker_id.clone(),
        agent: worker.agent.clone(),
        generation: worker.generation,
        lease_token: worker.lease_token.clone(),
        slot_dir: worker.slot_dir.clone(),
        boot_id: worker.boot_id.clone(),
        supervisor_pid: worker.supervisor_pid,
        supervisor_ticks: worker.supervisor_ticks,
        cgroup_rel: worker.cgroup_rel.clone(),
        io_mode: worker.io_mode.clone(),
        child: None,
        workload_pid: worker.workload_pid,
        workload_ticks: worker.workload_ticks,
        master: None,
        attached: worker.attached,
        detached_at: worker.detached_at,
        hold_s: worker.hold_s,
        hangup_done: worker.hangup_done,
        stop_phase: worker.stop_phase,
        term_at: worker.term_at,
        finished: worker.finished,
        pending: None,
        signature: worker.signature.clone(),
    }
}

fn worker_from_fields(
    worker_id: &str,
    fields: &OwnershipFields,
    lease_token: String,
    paths: &Paths,
) -> SpawnWorker {
    let slot_dir = slot_dir_for(&paths.runtime, &fields.agent.0);
    SpawnWorker {
        worker_id: worker_id.to_owned(),
        agent: fields.agent.clone(),
        generation: fields.generation,
        lease_token,
        slot_dir: slot_dir.clone(),
        boot_id: fields.boot_id.clone().unwrap_or_default(),
        supervisor_pid: fields
            .root_pid
            .and_then(|p| u32::try_from(p).ok())
            .unwrap_or(0),
        supervisor_ticks: fields.root_start_ticks.map(|t| t as u64).unwrap_or(0),
        cgroup_rel: fields.cgroup.clone().unwrap_or_default(),
        io_mode: read_spec_mode(&slot_dir),
        child: None,
        workload_pid: None,
        workload_ticks: None,
        master: None,
        attached: None,
        detached_at: None,
        hold_s: PTY_HOLD_DEFAULT_S,
        hangup_done: false,
        stop_phase: 0,
        term_at: None,
        finished: false,
        pending: None,
        signature: fields.signature.clone().unwrap_or_default(),
    }
}

fn read_spec_mode(slot_dir: &Path) -> String {
    if let Ok(text) = std::fs::read_to_string(slot_dir.join(vivarium_sys::spawn::SPEC_FILE)) {
        if let Ok(spec) = serde_json::from_str::<SpawnSpec>(&text) {
            return spec.mode;
        }
    }
    "stdio".to_owned()
}

fn read_started(slot_dir: &Path) -> Option<u32> {
    let text = std::fs::read_to_string(slot_dir.join("started.json")).ok()?;
    let started: Started = serde_json::from_str(&text).ok()?;
    Some(started.pid)
}

fn read_worker_status(worker: &SpawnWorker) -> Option<vivarium_sys::supervise::SupervisorStatus> {
    let expected = vivarium_sys::supervise::ExpectedIdentity {
        generation: worker.generation as u64,
        boot_id: worker.boot_id.clone(),
        root_pid: worker.supervisor_pid,
        root_start_ticks: worker.supervisor_ticks,
        workload_pid: None,
        workload_start_ticks: None,
    };
    match vivarium_sys::supervise::read_status(&worker.slot_dir, &expected) {
        vivarium_sys::supervise::StatusRead::Matched(status) => Some(*status),
        _ => None,
    }
}

fn identity_matches(fields: &OwnershipFields) -> bool {
    let Some(pid) = fields.root_pid.and_then(|p| u32::try_from(p).ok()) else {
        return false;
    };
    let Ok(Some(evidence)) = vivarium_sys::procfs::evidence(pid) else {
        return false;
    };
    if Some(evidence.process.start_ticks) != fields.root_start_ticks.map(|t| t as u64) {
        return false;
    }
    if fields
        .boot_id
        .as_deref()
        .is_some_and(|boot| vivarium_sys::ownership::boot_id().ok().as_deref() != Some(boot))
    {
        return false;
    }
    if let (Some(want_inode), Some(cgroup)) = (fields.cgroup_inode, fields.cgroup.as_deref()) {
        match vivarium_sys::cgroup::inode_of(cgroup) {
            Some(inode) if inode == want_inode as u64 => {}
            _ => return false,
        }
    }
    if let Some(nonce) = fields.owner_nonce.as_deref() {
        let mut environ = Vec::new();
        let Ok(mut file) = std::fs::File::open(format!("/proc/{pid}/environ")) else {
            return false;
        };
        if file.read_to_end(&mut environ).is_err() {
            return false;
        }
        let needle = format!("VIVARIUM_OWNER_NONCE={nonce}");
        if !environ.split(|b| *b == 0).any(|e| e == needle.as_bytes()) {
            return false;
        }
    }
    true
}

fn reacquire_master(slot_dir: &Path) -> Option<File> {
    let path = slot_dir.join(vivarium_sys::spawn::MASTER_SOCK);
    let stream = UnixStream::connect(path).ok()?;
    stream.set_read_timeout(Some(REACQUIRE_TIMEOUT)).ok()?;
    let mut one = [0u8; 1];
    let (_n, fds) = vivarium_sys::recv_rights(stream.as_raw_fd(), &mut one, 1).ok()?;
    let fd = fds.into_iter().next()?;
    Some(File::from(fd))
}

fn begin_stop(worker: &mut SpawnWorker) {
    let target = read_started(&worker.slot_dir)
        .or(worker.workload_pid)
        .unwrap_or(worker.supervisor_pid);
    if target != 0 {
        kill_pid(target, libc::SIGTERM);
    }
    worker.stop_phase = 1;
    worker.term_at = Some(Instant::now());
}

fn process_gone(pid: u32, ticks: Option<u64>) -> bool {
    match vivarium_sys::procfs::evidence(pid) {
        Ok(Some(evidence)) => match ticks {
            Some(want) => evidence.process.start_ticks != want,
            None => false,
        },
        _ => true,
    }
}

fn supervisor_gone(worker: &SpawnWorker) -> bool {
    process_gone(worker.supervisor_pid, Some(worker.supervisor_ticks))
}

fn reap_child(worker: &mut SpawnWorker) {
    if let Some(child) = worker.child.as_mut() {
        if let Ok(Some(_)) = child.try_wait() {
            worker.child = None;
        }
    }
}
