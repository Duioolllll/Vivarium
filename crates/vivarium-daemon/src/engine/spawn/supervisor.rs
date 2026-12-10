//! Supervisor file protocol reads + identity verification.

use super::*;

pub(super) fn wait_ready(slot_dir: &Path) -> Result<Ready, RpcError> {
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

pub(super) fn wait_started(slot_dir: &Path) -> (Option<u32>, Option<u64>) {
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
pub(super) fn verify_supervisor(
    ready: &Ready,
    nonce: &str,
    boot_id: &str,
) -> Result<String, RpcError> {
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

pub(super) fn spawn_value(worker: &SpawnWorker) -> Value {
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

pub(super) fn clone_worker_head(worker: &SpawnWorker) -> SpawnWorker {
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

pub(super) fn worker_from_fields(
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

pub(super) fn read_spec_mode(slot_dir: &Path) -> String {
    if let Ok(text) = std::fs::read_to_string(slot_dir.join(vivarium_sys::spawn::SPEC_FILE)) {
        if let Ok(spec) = serde_json::from_str::<SpawnSpec>(&text) {
            return spec.mode;
        }
    }
    "stdio".to_owned()
}

pub(super) fn read_started(slot_dir: &Path) -> Option<u32> {
    let text = std::fs::read_to_string(slot_dir.join("started.json")).ok()?;
    let started: Started = serde_json::from_str(&text).ok()?;
    Some(started.pid)
}

pub(super) fn read_worker_status(
    worker: &SpawnWorker,
) -> Option<vivarium_sys::supervise::SupervisorStatus> {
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

pub(super) fn identity_matches(fields: &OwnershipFields) -> bool {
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

pub(super) fn reacquire_master(slot_dir: &Path) -> Option<File> {
    let path = slot_dir.join(vivarium_sys::spawn::MASTER_SOCK);
    let stream = UnixStream::connect(path).ok()?;
    stream.set_read_timeout(Some(REACQUIRE_TIMEOUT)).ok()?;
    let mut one = [0u8; 1];
    let (_n, fds) = vivarium_sys::recv_rights(stream.as_raw_fd(), &mut one, 1).ok()?;
    let fd = fds.into_iter().next()?;
    Some(File::from(fd))
}

pub(super) fn begin_stop(worker: &mut SpawnWorker) {
    let target = read_started(&worker.slot_dir)
        .or(worker.workload_pid)
        .unwrap_or(worker.supervisor_pid);
    if target != 0 {
        kill_pid(target, libc::SIGTERM);
    }
    worker.stop_phase = 1;
    worker.term_at = Some(Instant::now());
}

pub(super) fn process_gone(pid: u32, ticks: Option<u64>) -> bool {
    match vivarium_sys::procfs::evidence(pid) {
        Ok(Some(evidence)) => match ticks {
            Some(want) => evidence.process.start_ticks != want,
            None => false,
        },
        _ => true,
    }
}

pub(super) fn supervisor_gone(worker: &SpawnWorker) -> bool {
    process_gone(worker.supervisor_pid, Some(worker.supervisor_ticks))
}

pub(super) fn reap_child(worker: &mut SpawnWorker) {
    if let Some(child) = worker.child.as_mut() {
        if let Ok(Some(_)) = child.try_wait() {
            worker.child = None;
        }
    }
}
