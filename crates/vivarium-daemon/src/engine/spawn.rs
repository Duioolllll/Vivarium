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

mod launch;
mod supervisor;

use supervisor::{
    begin_stop, clone_worker_head, identity_matches, process_gone, reacquire_master, read_started,
    read_worker_status, reap_child, spawn_value, supervisor_gone, verify_supervisor, wait_ready,
    wait_started, worker_from_fields,
};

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
    pub limits: super::admission::RequestedLimits,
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
        let (record, agent) = self.spawn_lease_check(&request.worker_id, &request.lease)?;
        if record.state.is_terminal() {
            // Terminal rows with a recorded exit answer exited; never-
            // launched terminal rows (e.g. admission-rejected queued
            // spawns) have no recoverable worker, so answer with the
            // terminal refusal instead of "ownership row missing" —
            // a waiting client must exit, not poll forever (R-D9).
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
            let diagnostic = record.diagnostic.clone().unwrap_or_default();
            let detail = diagnostic
                .strip_prefix("admission rejected: ")
                .unwrap_or(&diagnostic);
            if diagnostic.starts_with("admission rejected")
                || detail.contains("exceeds admission capacity")
            {
                return Err(RpcError::with_data(
                    vivarium_core::runtime_model::RpcErrorCode::Capacity.code(),
                    format!("capacity: {detail}"),
                    json!({"code": "capacity"}),
                ));
            }
            return Err(RpcError::domain(if diagnostic.is_empty() {
                "spawn reservation ended before launch".to_owned()
            } else {
                diagnostic
            }));
        }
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
        let stale_client = worker.attached;
        worker.attached = Some(client);
        worker.detached_at = None;
        worker.stop_phase = 0;
        worker.term_at = None;
        worker.hangup_done = false;
        if worker.io_mode == "pty" && worker.master.is_none() && !worker.finished {
            worker.master = reacquire_master(&worker.slot_dir);
        }
        let (value, fds) = self.spawn_reply(self.spawns.get(&worker_id).unwrap());
        if let Some(old) = stale_client.filter(|old| *old != client) {
            self.spawn_attachments.remove(&old);
        }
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
                // D5: never-launched Queued rows terminalize via Cancel
                // (LaunchFailed is only valid from Starting).
                self.store.transition_reservation(
                    &record.id,
                    vivarium_core::runtime_model::ReservationEvent::Cancel,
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
            // D6: a superseded client's late disconnect must not detach
            // a worker that a newer client has since attached to.
            let still_attached = self
                .spawns
                .get(&worker_id)
                .is_some_and(|worker| worker.attached == Some(client));
            if !still_attached {
                return;
            }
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
                    if let Err(err) = self.store.transition_reservation(
                        &worker_id,
                        vivarium_core::runtime_model::ReservationEvent::Cancel,
                        Some(worker.generation),
                        now,
                        Some("client disconnected while queued".into()),
                    ) {
                        eprintln!("vivarium: cannot cancel queued spawn {worker_id}: {err}");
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

    /// D1 stop fallback for DaemonSpawn ids (never in the agents
    /// map): queued spawns are cancelled without starting; running
    /// spawns are stopped only after supervisor+workload identity
    /// (pid/ticks/boot/cgroup inode) verifies. Returns the reply
    /// view, or None when this is not a spawn id.
    pub(super) fn stop_spawn_for_agent(&mut self, id: &AgentId) -> Result<Option<Value>, RpcError> {
        let Some(worker_id) = self
            .spawns
            .iter()
            .find(|(_, worker)| &worker.agent == id || worker.worker_id == id.0)
            .map(|(key, _)| key.clone())
        else {
            return Ok(None);
        };
        let view = self
            .exec_views()
            .into_iter()
            .find(|view| &view.id == id)
            .map(|view| json!(view));
        let queued = {
            let worker = self.spawns.get(&worker_id).expect("spawn worker present");
            if worker.finished {
                return Ok(view);
            }
            worker.pending.is_some()
        };
        if queued {
            self.admission.cancel(id);
            self.release_spawn_reservation(&worker_id);
            self.admission.finish(id);
            if let Some(worker) = self.spawns.get_mut(&worker_id) {
                worker.pending.take();
                worker.finished = true;
            }
            return Ok(view);
        }
        let fields = self
            .store
            .ownership_fields(id)
            .map_err(public_error)?
            .ok_or_else(|| RpcError::domain("spawn ownership row missing"))?;
        let (supervisor_pid, supervisor_ticks, workload_pid, workload_ticks, cgroup_rel, boot_id) = {
            let worker = self.spawns.get(&worker_id).expect("spawn worker present");
            (
                worker.supervisor_pid,
                worker.supervisor_ticks,
                worker.workload_pid,
                worker.workload_ticks,
                worker.cgroup_rel.clone(),
                worker.boot_id.clone(),
            )
        };
        let supervisor_ok = supervisor_pid > 0
            && !process_gone(supervisor_pid, Some(supervisor_ticks))
            && fields
                .boot_id
                .as_deref()
                .is_some_and(|boot| boot == boot_id)
            && match fields.cgroup_inode {
                None => true,
                Some(recorded) => {
                    vivarium_sys::cgroup::inode_of(&cgroup_rel).map(|inode| inode as i64)
                        == Some(recorded)
                }
            };
        if !supervisor_ok {
            return Err(RpcError::domain(format!(
                "spawn identity mismatch: refusing to stop {id}"
            )));
        }
        let worker = self
            .spawns
            .get_mut(&worker_id)
            .expect("spawn worker present");
        let workload_alive = match (workload_pid, workload_ticks) {
            (Some(pid), ticks) => pid > 0 && !process_gone(pid, ticks),
            _ => false,
        };
        if workload_alive {
            // Identity verified above (supervisor ticks + workload
            // ticks); begin_stop SIGTERMs the workload, then the
            // tick kill_phase cgroup-kills after grace.
            begin_stop(worker);
        } else {
            worker.stop_phase = 1;
            worker.term_at = Some(Instant::now());
        }
        Ok(view)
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
                if let Ok(Some(record)) = self.store.reservation(&worker.worker_id.clone()) {
                    let _ = self.store.fail_or_cancel_reservation(
                        &record,
                        now,
                        Some("spawn claim failed".into()),
                    );
                }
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
            &pending.limits,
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
            // E2-R3: one queue order — promote only when the ledger
            // actually holds this agent. A missing queue ticket is
            // NOT proof of admission: with the reject capacity
            // policy decide() removes over-capacity tickets without
            // inserting them into the ledger (D9), and such a spawn
            // must end terminal instead of launching.
            if self.admission.is_admitted(&worker.agent) {
                return self.promote_pending(worker, pending);
            }
            let mut rejection: Option<String> = None;
            if self.admission.queue_position(&worker.agent).is_some() {
                let decision = self.admission.recheck(&worker.agent.clone(), sample);
                if decision
                    .as_ref()
                    .is_some_and(|decision| decision.admitted())
                {
                    return self.promote_pending(worker, pending);
                }
                if self.admission.queue_position(&worker.agent).is_some() {
                    worker.pending = Some(pending);
                    return false;
                }
                rejection = decision.map(|decision| decision.memory.capacity_diagnostic());
            }
            // Rejected (ticket removed, never admitted) or never
            // submitted: terminalize instead of launching.
            self.admission.cancel(&worker.agent);
            self.admission.finish(&worker.agent.clone());
            let now = chrono::Utc::now().timestamp();
            let _ =
                self.store.transition_reservation(
                    &worker.worker_id.clone(),
                    vivarium_core::runtime_model::ReservationEvent::Cancel,
                    Some(worker.generation),
                    now,
                    Some(rejection.unwrap_or_else(|| {
                        "admission rejected: reservation exceeds capacity".into()
                    })),
                );
            worker.finished = true;
            return true;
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
        // cgroup.kill stays inside the configured slice/scope only:
        // the recorded cgroup must end with the nested slice path
        // (systemd nesting for dashed slices) plus this unit.
        let suffix = vivarium_sys::cgroup::slice_rel_path(&self.startup_slice).map(|rel| {
            format!(
                "{}/{}",
                rel.display(),
                vivarium_sys::tmux::unit(&worker.agent)
            )
        });
        if let Some(suffix) = suffix {
            if worker.cgroup_rel.ends_with(&suffix) {
                if let Some(abs) = vivarium_sys::cgroup::absolute(&worker.cgroup_rel) {
                    let _ = std::fs::write(abs.join("cgroup.kill"), "1");
                }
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
