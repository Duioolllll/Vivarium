//! `vivarium exec` admission + reservation-claim path (ARCH §2.4/§4).

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use vivarium_core::config::Config;
use vivarium_core::runtime_model::{
    ExecutionMode, IoMode, Launch as LaunchKindModel, Placement, RpcErrorCode,
};
use vivarium_core::{AgentId, AgentState, Event, Metric, MIB};

use super::{
    cpu_quota, estimate_from_store, public_error, signature_string, timestamp, AgentView, Backend,
    Engine,
};
use crate::integration::load_config;
use crate::providers::adapter_id_for;
use crate::rpc::RpcError;
use crate::store::{
    NewReservation, ReservationError, MAX_IDEMPOTENCY_KEY_LEN, MAX_LEASE_TOKEN_LEN,
    MIN_LEASE_TOKEN_LEN, RESERVATION_TTL_DEFAULT_S,
};

pub(super) fn parse<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params).map_err(|_| RpcError::invalid())
}

/// One-line remedy text for an exec placement refusal (ARCH §2.6:
/// stderr is `vivarium: refused: <code>: <detail>`).
pub(super) fn exec_refusal_detail(code: &str) -> &'static str {
    match code {
        "cgroup_v1" => "a unified cgroup v2 hierarchy is required",
        "windows_binary" => "Windows executables cannot run under cgroup control; use the Linux build",
        "no_systemd_user" => "no systemd user manager found; log in or enable lingering first",
        "parent_limit_escape" => {
            "the caller sits under a finite ancestor limit; run through the harness nested placement instead"
        }
        "domain_metrics_unavailable" => {
            "admission domain metrics are unavailable; retry once measurement recovers"
        }
        _ => "placement refused",
    }
}

pub(super) fn reservation_rpc(error: ReservationError) -> RpcError {
    match &error {
        ReservationError::LeaseMismatch(_) => RpcError::new(
            RpcErrorCode::Lease.code(),
            "lease token mismatch for exec reservation",
        ),
        ReservationError::IdempotencyConflict(key) => RpcError::new(
            RpcErrorCode::IdempotencyConflict.code(),
            format!("idempotency key reused with different parameters: {key}"),
        ),
        _ => RpcError::domain(error.to_string()),
    }
}

pub(super) fn exec_params_hash(agent: &str, worktree: &Path, pid: u32, reserve: u64) -> String {
    let hash = vivarium_core::history::fnv1a64(
        format!("{agent}:{}:{pid}:{reserve}", worktree.display()).as_bytes(),
    );
    format!("{hash:016x}")
}

#[allow(clippy::too_many_arguments)]
fn exec_prepare_reply(
    agent_id: &str,
    reservation_id: &str,
    generation: i64,
    reserved_bytes: u64,
    owner_nonce: String,
    lease_token: String,
    adapter: &str,
    io_mode: String,
    cgroup: String,
    slice: &str,
    limits: &super::admission::RequestedLimits,
) -> Value {
    let agent = AgentId(agent_id.to_string());
    let mut value = json!({
        "agent_id": agent_id,
        "reservation_id": reservation_id,
        "generation": generation,
        "reserved_bytes": reserved_bytes,
        "owner_nonce": owner_nonce,
        "lease_token": lease_token,
        "unit": vivarium_sys::tmux::unit(&agent),
        "slice": slice,
        "cgroup": cgroup,
        "adapter": adapter,
        "io_mode": io_mode,
        "placement": Placement::Standalone.as_str(),
        "launch": LaunchKindModel::InPlaceExec.as_str(),
    });
    // Additive + optional (D3): absent for providers without hard
    // limits and absent from old daemon replies; old clients ignore.
    if let Some(max) = limits.memory_max_bytes {
        value["memory_max_bytes"] = json!(max);
    }
    if let Some(swap) = limits.memory_swap_max_bytes {
        value["memory_swap_max_bytes"] = json!(swap);
    }
    if let Some((quota, period)) = limits.cpu_max {
        value["cpu_max"] = json!([quota, period]);
    }
    if let Some(weight) = limits.cpu_weight {
        value["cpu_weight"] = json!(weight);
    }
    value
}

/// Capacity refusal for a reservation already ended by the reject
/// policy (D10): same shape as a direct capacity refusal so the CLI
/// exits 78 instead of retrying a generic terminal error forever.
fn rejected_capacity_refusal(record: &crate::store::ReservationRecord) -> RpcError {
    let detail = record
        .diagnostic
        .as_deref()
        .map(|d| d.strip_prefix("capacity_lost: ").unwrap_or(d))
        .unwrap_or("reservation exceeds admission capacity");
    RpcError::with_data(
        vivarium_core::runtime_model::RpcErrorCode::Capacity.code(),
        format!("capacity: {detail}"),
        json!({"code": "capacity"}),
    )
}

/// InPlace identity check (ARCH §3): pid + start ticks + boot id must
/// match the recorded row and `VIVARIUM_OWNER_NONCE` in the workload
/// environment must equal the DB nonce.
pub(super) fn exec_identity_matches(fields: &crate::store::OwnershipFields) -> bool {
    let Some(pid) = fields.root_pid.and_then(|pid| u32::try_from(pid).ok()) else {
        return false;
    };
    let Ok(Some(evidence)) = vivarium_sys::procfs::evidence(pid) else {
        return false;
    };
    if Some(evidence.process.start_ticks) != fields.root_start_ticks.map(|ticks| ticks as u64) {
        return false;
    }
    if fields
        .boot_id
        .as_deref()
        .is_some_and(|boot| vivarium_sys::ownership::boot_id().ok().as_deref() != Some(boot))
    {
        return false;
    }
    let Some(nonce) = fields.owner_nonce.as_deref() else {
        return false;
    };
    let Ok(environ) = std::fs::read(format!("/proc/{pid}/environ")) else {
        return false;
    };
    environ
        .split(|byte| *byte == 0)
        .any(|entry| entry == format!("VIVARIUM_OWNER_NONCE={nonce}").as_bytes())
}

/// Positive evidence the recorded client pid is gone on this boot:
/// /proc has no such pid, or the pid was reused (different start
/// ticks). Read errors are not evidence. Used only with an
/// empty/absent scope check (D2 fast sweep).
pub(super) fn exec_client_gone(fields: &crate::store::OwnershipFields) -> bool {
    let Some(pid) = fields.root_pid.and_then(|pid| u32::try_from(pid).ok()) else {
        return false;
    };
    let Some(boot) = fields.boot_id.as_deref() else {
        return false;
    };
    if vivarium_sys::ownership::boot_id().ok().as_deref() != Some(boot) {
        return false;
    }
    match vivarium_sys::procfs::evidence(pid) {
        Ok(None) => true,
        Ok(Some(evidence)) => fields
            .root_start_ticks
            .map(|ticks| evidence.process.start_ticks != ticks as u64)
            .unwrap_or(false),
        Err(_) => false,
    }
}

/// `vivarium exec` admission request (Standalone × InPlaceExec slice).
/// `pid` is the wrapper process that will exec in place; `program` is
/// the workload argv[0] as text (placement probing only).
#[derive(Deserialize)]
pub(super) struct ExecPrepare {
    agent: String,
    worktree: PathBuf,
    pid: u32,
    program: String,
    io_mode: String,
    idempotency_key: String,
    /// Client-held lease token (M-9): digest-verified on replay;
    /// generated by the daemon and returned once when absent.
    #[serde(default)]
    lease_token: Option<String>,
}

pub(super) struct PreparedExec {
    config: Config,
    reserve: u64,
    sample: vivarium_core::admission::AdmissionSample,
    evidence_ticks: u64,
    boot_id: String,
    signature: String,
    limits: super::admission::RequestedLimits,
}

/// Lifecycle-lane preparation for exec.prepare (B5): all I/O
/// (placement probe, config load, admission sample, /proc reads)
/// happens here off the scheduler thread.
pub(super) fn prepare_exec<B: Backend>(
    backend: &B,
    config_path: &Path,
    state_path: &Path,
    request: &ExecPrepare,
) -> Result<PreparedExec, RpcError> {
    if let Some(code) = backend.exec_refusal(request.pid, &request.program) {
        return Err(RpcError::with_data(
            RpcErrorCode::PlacementRefused.code(),
            format!("{code}: {}", exec_refusal_detail(code)),
            json!({"code": code}),
        ));
    }
    let config = load_config(config_path, Some(&request.worktree)).map_err(public_error)?;
    // D96: same estimator path as `run` — manual reserve wins,
    // otherwise the history quantile for this command signature.
    let signature = vivarium_core::history::CommandSignature::new(
        &request.worktree,
        std::slice::from_ref(&request.program),
    );
    let signature_string = signature_string(&signature).map_err(public_error)?;
    let reserve = match config
        .agents
        .get(&request.agent)
        .and_then(|provider| provider.memory_reserve_mb)
    {
        Some(mb) => mb * MIB,
        None => {
            let store = crate::store::Store::connect(&state_path.join("vivarium.sqlite3"))
                .map_err(public_error)?;
            estimate_from_store(&store, &signature, config.admission).map_err(public_error)?
        }
    };
    let reserve = config.admission.floor_bytes(reserve).max(MIB);
    // D3: provider hard limits travel to the CLI scope creator and
    // are read back inside the scope before the payload execve.
    let mut limits =
        super::admission::requested_limits(&config, &request.agent, backend.platform().cpu_cores())
            .map_err(public_error)?;
    // R2 parity with run: cap swap at 0 alongside a memory max.
    let caps = backend.platform().capabilities();
    if limits.memory_max_bytes.is_some() && caps.delegated_memory && caps.swap {
        limits.memory_swap_max_bytes = Some(0);
    }
    limits.ensure_covers(reserve)?;
    let sample = super::enforce::build_admission_sample(backend.platform());
    let memory = vivarium_core::admission::Admission::new(config.admission)
        .check_memory(&sample, Some(reserve));
    if memory.exceeds_capacity(reserve) {
        return Err(RpcError::with_data(
            RpcErrorCode::Capacity.code(),
            format!("capacity: {}", memory.capacity_diagnostic()),
            json!({"code": "capacity"}),
        ));
    }
    let evidence = vivarium_sys::procfs::evidence(request.pid)
        .ok()
        .flatten()
        .filter(|evidence| evidence.process.pid == request.pid)
        .ok_or_else(|| RpcError::domain("caller process vanished before exec"))?;
    let boot_id = vivarium_sys::ownership::boot_id().map_err(|err| public_error(err.into()))?;
    Ok(PreparedExec {
        config,
        reserve,
        sample,
        evidence_ticks: evidence.process.start_ticks,
        boot_id,
        signature: signature_string,
        limits,
    })
}

impl<B: Backend> Engine<B> {
    /// Admission + reservation claim for `vivarium exec`
    /// (Standalone x InPlaceExec, ARCH \u00a72.4/\u00a74, A-4; F1/F3 unified):
    /// probe placement, hard-capacity fail-closed, then the SAME
    /// submit->decide path as `run`. When the job does not fit the
    /// reservation stays Queued and the reply says `queued`; the
    /// CLI re-sends with the same idempotency key (promotion chosen:
    /// replay re-evaluates through decide/recheck). Spawn/exec
    /// happens only after Admitted, with the ledger entry inserted
    /// by decide() before any process starts. Terminal replays
    /// return the terminal outcome, never a go-ahead (F2).
    pub(super) fn exec_prepare(
        &mut self,
        peer_pid: Option<u32>,
        request: ExecPrepare,
    ) -> Result<Value, RpcError> {
        let prepared = match prepare_exec(
            &*self.backend,
            &self.paths.config,
            &self.paths.state,
            &request,
        ) {
            Ok(prepared) => prepared,
            Err(err) if err.code == vivarium_core::runtime_model::RpcErrorCode::Capacity.code() => {
                // D10: a tick may already have rejected the queued
                // ticket under the reject policy; end the persisted
                // reservation too instead of leaving it Queued until
                // the sweep. No row yet (first-ever refusal): no-op.
                self.end_rejected_exec_on_refusal(&request);
                return Err(err);
            }
            Err(err) => return Err(err),
        };
        self.exec_prepare_finish(peer_pid, request, prepared)
    }

    /// D10: end a previously queued exec reservation when a replay
    /// is capacity-refused at prepare (its ticket may already have
    /// been rejected by tick decide under the reject policy).
    fn end_rejected_exec_on_refusal(&mut self, request: &ExecPrepare) {
        let (Ok(Some(evidence)), Ok(boot_id)) = (
            vivarium_sys::procfs::evidence(request.pid),
            vivarium_sys::ownership::boot_id(),
        ) else {
            return;
        };
        let Ok(Some(fields)) =
            self.store
                .in_place_by_identity(request.pid, evidence.process.start_ticks, &boot_id)
        else {
            return;
        };
        let reservation_id = format!("exec-{}", fields.agent.0);
        let now = chrono::Utc::now().timestamp();
        self.end_exec_reservation(&reservation_id, &fields.agent, now);
    }

    /// Cancel + release a non-terminal exec reservation (valid
    /// transitions per state via the store loop) and drop its
    /// admission ledger entry. Used by rejected-decision handling.
    fn end_exec_reservation(&mut self, reservation_id: &str, agent: &AgentId, now: i64) {
        self.admission.cancel(agent);
        let mut current = match self.store.reservation(reservation_id) {
            Ok(Some(record)) => record,
            _ => return,
        };
        for _ in 0..3 {
            if current.state.is_terminal() {
                break;
            }
            match self
                .store
                .release_reservation(reservation_id, Some(current.generation), now)
            {
                Ok(next) => current = next,
                Err(err) => {
                    eprintln!("vivarium: cannot end rejected exec reservation: {err}");
                    break;
                }
            }
        }
        self.admission.finish(agent);
    }

    /// Scheduler-thread tail of exec.prepare (B5): claim + record
    /// only; all I/O happened in prepare_exec on a Lifecycle worker
    /// (or inline for direct/internal calls).
    pub(super) fn exec_prepare_finish(
        &mut self,
        peer_pid: Option<u32>,
        request: ExecPrepare,
        prepared: PreparedExec,
    ) -> Result<Value, RpcError> {
        let PreparedExec {
            config,
            reserve,
            mut sample,
            evidence_ticks,
            boot_id,
            limits,
            signature,
        } = prepared;
        if request.idempotency_key.is_empty()
            || request.idempotency_key.len() > MAX_IDEMPOTENCY_KEY_LEN
        {
            return Err(RpcError::invalid());
        }
        let io_mode = match request.io_mode.as_str() {
            "tty" => IoMode::Tty,
            "stdio" => IoMode::Stdio,
            _ => return Err(RpcError::invalid()),
        };
        ExecutionMode::new(Placement::Standalone, LaunchKindModel::InPlaceExec, io_mode)
            .map_err(|_| RpcError::invalid())?;
        // B2: bind the asserted pid to the socket peer when known.
        if let Some(peer) = peer_pid {
            if peer != request.pid {
                return Err(RpcError::invalid());
            }
        }
        let adapter = adapter_id_for(&request.agent);
        let now = chrono::Utc::now().timestamp();
        if config.slice != self.startup_slice && !self.slice_drift_logged {
            eprintln!(
                "vivarium: global slice changed to {} while daemon runs with {}; restart the daemon to apply",
                config.slice, self.startup_slice
            );
            self.slice_drift_logged = true;
        }
        sample.memory_psi = if self.admission.uses_memory_psi() {
            self.psi(vivarium_core::PsiResource::Memory)
        } else {
            vivarium_core::Metric::Unavailable
        };
        let presented = request
            .lease_token
            .clone()
            .filter(|token| !token.is_empty());
        if let Some(token) = &presented {
            if !(MIN_LEASE_TOKEN_LEN..=MAX_LEASE_TOKEN_LEN).contains(&token.len()) {
                return Err(RpcError::invalid());
            }
        }
        // B3: dedup by workload identity before creating anything.
        if let Some(fields) = self
            .store
            .in_place_by_identity(request.pid, evidence_ticks, &boot_id)
            .map_err(public_error)?
        {
            let reservation_id = format!("exec-{}", fields.agent.0);
            if let Some(record) = self
                .store
                .reservation(&reservation_id)
                .map_err(reservation_rpc)?
            {
                if record.state.is_terminal() {
                    if record.state == vivarium_core::runtime_model::ReservationState::Rejected {
                        return Err(rejected_capacity_refusal(&record));
                    }
                    return Err(RpcError::domain(format!(
                        "exec reservation already {}",
                        record.state.as_str()
                    )));
                }
                let holder = presented.as_ref().is_some_and(|token| {
                    record.lease_token_hash.as_deref()
                        == Some(crate::store::hash_lease_token(token).as_str())
                });
                let holder_token = if holder { presented.clone() } else { None };
                return self.exec_promote_or_reply(
                    fields,
                    &record,
                    holder_token,
                    &adapter,
                    &request,
                    reserve,
                    sample,
                    now,
                    &limits,
                );
            }
        }
        // Create (or idempotency-replay) the Queued reservation.
        let (token_plain, fresh) = match &presented {
            Some(token) => (token.clone(), false),
            None => (
                vivarium_sys::random_hex_bytes(16)
                    .map_err(|_| anyhow!("cannot generate random bytes"))
                    .map_err(public_error)?,
                true,
            ),
        };
        let params_hash = exec_params_hash(&request.agent, &request.worktree, request.pid, reserve);
        let candidate = vivarium_sys::random_hex_bytes(6)
            .map_err(|_| anyhow!("cannot generate random bytes"))
            .map_err(public_error)?;
        let created = self
            .store
            .create_reservation(
                NewReservation {
                    id: Some(format!("exec-{candidate}")),
                    reserved_bytes: reserve,
                    ttl_s: Some(RESERVATION_TTL_DEFAULT_S),
                    lease_token_hash: Some(token_plain.clone()),
                    idempotency_key: Some(request.idempotency_key.clone()),
                    params_hash: Some(params_hash),
                },
                now,
            )
            .map_err(reservation_rpc)?;
        let current = self
            .store
            .reservation(&created.id)
            .map_err(reservation_rpc)?
            .ok_or_else(|| RpcError::domain("exec reservation vanished"))?;
        if current.state.is_terminal() {
            return Err(RpcError::domain(format!(
                "exec reservation already {}",
                current.state.as_str()
            )));
        }
        let agent_id = current
            .id
            .strip_prefix("exec-")
            .unwrap_or(&candidate)
            .to_owned();
        let agent = AgentId(agent_id.clone());
        let holder = fresh
            || presented.as_ref().is_some_and(|token| {
                current.lease_token_hash.as_deref()
                    == Some(crate::store::hash_lease_token(token).as_str())
            });
        let holder_token = if holder { Some(token_plain) } else { None };
        // Ownership row at create (stable nonce, identity fixed):
        // crash windows after this point are sweep/replay-safe.
        let fields = match self.store.ownership_fields(&agent).map_err(public_error)? {
            Some(fields) => fields,
            None => {
                let owner_nonce = vivarium_sys::random_hex_bytes(32)
                    .map_err(|_| anyhow!("cannot generate random bytes"))
                    .map_err(public_error)?;
                let unit = vivarium_sys::tmux::unit(&agent);
                let cgroup = vivarium_sys::cgroup::agent_scope_path(&self.startup_slice, &unit)
                    .unwrap_or_default();
                if let Err(err) = self.store.record_in_place_ownership(
                    &agent,
                    current.generation,
                    &owner_nonce,
                    &boot_id,
                    request.pid,
                    evidence_ticks,
                    &cgroup,
                    &request.agent,
                    &signature,
                ) {
                    if let Err(fail_err) = self.store.fail_reservation(
                        &current.id,
                        Some(current.generation),
                        now,
                        Some("cannot record exec ownership".into()),
                    ) {
                        eprintln!("vivarium: cannot fail exec reservation: {fail_err}");
                    }
                    return Err(public_error(err));
                }
                self.store
                    .ownership_fields(&agent)
                    .map_err(public_error)?
                    .ok_or_else(|| RpcError::domain("exec ownership row missing"))?
            }
        };
        self.exec_promote_or_reply(
            fields,
            &current,
            holder_token,
            &adapter,
            &request,
            reserve,
            sample,
            now,
            &limits,
        )
    }

    /// Shared exec promotion/reply tail: Starting/Active replay as
    /// go-ahead; Queued/Reserved re-evaluates through decide
    /// (replay promotion) and claims only when admitted AND the
    /// caller proved lease possession; otherwise replies queued.
    #[allow(clippy::too_many_arguments)]
    fn exec_promote_or_reply(
        &mut self,
        fields: crate::store::OwnershipFields,
        record: &crate::store::ReservationRecord,
        holder_token: Option<String>,
        adapter: &str,
        request: &ExecPrepare,
        reserve: u64,
        sample: vivarium_core::admission::AdmissionSample,
        now: i64,
        limits: &super::admission::RequestedLimits,
    ) -> Result<Value, RpcError> {
        use vivarium_core::runtime_model::ReservationState;
        let agent_id = fields.agent.0.clone();
        let go_reply = |this: &Self, record: &crate::store::ReservationRecord| {
            let mut value = exec_prepare_reply(
                &agent_id,
                &record.id,
                fields.generation,
                record.reserved_bytes,
                fields.owner_nonce.clone().unwrap_or_default(),
                holder_token.clone().unwrap_or_default(),
                adapter,
                request.io_mode.clone(),
                fields.cgroup.clone().unwrap_or_default(),
                &this.startup_slice,
                limits,
            );
            value["state"] = json!("claimed");
            if holder_token.is_none() {
                value.as_object_mut().map(|obj| obj.remove("lease_token"));
            }
            value
        };
        match record.state {
            ReservationState::Starting | ReservationState::Active => Ok(go_reply(self, record)),
            ReservationState::Queued
            | ReservationState::Reserved
            | ReservationState::CapacityLost
            | ReservationState::Requested
            | ReservationState::Evicted
            | ReservationState::Stopping => {
                let Some(token) = holder_token.clone() else {
                    // No lease proof: report queued without promoting
                    // or leaking the token.
                    let mut value = go_reply(self, record);
                    value["state"] = json!("queued");
                    return Ok(value);
                };
                let (admitted, rejected_memory) = if record.state == ReservationState::Reserved {
                    // Admitted+fit before a restart: ledger re-registered
                    // by recover(); claim directly.
                    (true, None)
                } else if self.admission.queue_position(&fields.agent).is_some() {
                    match self.admission.recheck(&fields.agent, sample) {
                        Some(decision) => {
                            let rejected = !decision.admitted()
                                && decision.reason
                                    == vivarium_core::admission::Reason::ReservationExceedsCapacity
                                && self.admission.queue_position(&fields.agent).is_none();
                            (
                                decision.admitted(),
                                rejected.then_some(decision.memory.clone()),
                            )
                        }
                        None => (false, None),
                    }
                } else {
                    match self.admission.submit(
                        vivarium_core::admission::Job {
                            id: fields.agent.clone(),
                            priority: vivarium_core::Priority::Interactive,
                            expected_peak_bytes: Some(reserve),
                        },
                        sample,
                    ) {
                        Ok(decision) => {
                            let rejected = !decision.admitted()
                                && decision.reason
                                    == vivarium_core::admission::Reason::ReservationExceedsCapacity
                                && self.admission.queue_position(&fields.agent).is_none();
                            (
                                decision.admitted(),
                                rejected.then_some(decision.memory.clone()),
                            )
                        }
                        // D4: a tick decide() may already have consumed
                        // the ticket and counted the reserve in the
                        // ledger (apply_admission does not apply to
                        // exec). The ledger entry is the single count;
                        // fall through to the fit+claim below exactly
                        // once (store transitions guard duplicates).
                        Err(vivarium_core::admission::AdmissionError::Duplicate(_)) => (true, None),
                        Err(err) => return Err(RpcError::domain(err.to_string())),
                    }
                };
                if let Some(memory) = rejected_memory {
                    // D10: reject policy removed the ticket. End the
                    // reservation and refuse like a direct capacity
                    // refusal (CLI exit 78) instead of queued-forever.
                    self.end_exec_reservation(&record.id, &fields.agent, now);
                    return Err(RpcError::with_data(
                        vivarium_core::runtime_model::RpcErrorCode::Capacity.code(),
                        format!("capacity: {}", memory.capacity_diagnostic()),
                        json!({"code": "capacity"}),
                    ));
                }
                if !admitted {
                    let mut value = go_reply(self, record);
                    value["state"] = json!("queued");
                    return Ok(value);
                }
                // Admitted: ledger already counts this reservation.
                let claimed = if record.state == ReservationState::Reserved {
                    self.store
                        .claim_reservation(&record.id, Some(&token), Some(record.generation), now)
                        .map_err(reservation_rpc)
                } else {
                    match self
                        .store
                        .fit_reservation(&record.id, Some(record.generation), now)
                    {
                        Ok(fitted) => self
                            .store
                            .claim_reservation(
                                &record.id,
                                Some(&token),
                                Some(fitted.generation),
                                now,
                            )
                            .map_err(reservation_rpc),
                        Err(err) => Err(reservation_rpc(err)),
                    }
                };
                let claimed = match claimed {
                    Ok(claimed) => claimed,
                    Err(err) => {
                        self.admission.finish(&fields.agent);
                        if let Err(fail_err) = self.store.fail_reservation(
                            &record.id,
                            Some(record.generation),
                            now,
                            Some("exec claim failed".into()),
                        ) {
                            eprintln!("vivarium: cannot fail exec reservation: {fail_err}");
                        }
                        return Err(err);
                    }
                };
                // Refresh the ownership generation to the claimed one.
                let unit = vivarium_sys::tmux::unit(&fields.agent);
                let cgroup = fields.cgroup.clone().unwrap_or_else(|| {
                    vivarium_sys::cgroup::agent_scope_path(&self.startup_slice, &unit)
                        .unwrap_or_default()
                });
                if let Err(err) = self.store.record_in_place_ownership(
                    &fields.agent,
                    claimed.generation,
                    &fields.owner_nonce.clone().unwrap_or_default(),
                    &fields.boot_id.clone().unwrap_or_default(),
                    fields
                        .root_pid
                        .and_then(|pid| u32::try_from(pid).ok())
                        .unwrap_or(request.pid),
                    fields.root_start_ticks.unwrap_or(0) as u64,
                    &cgroup,
                    fields.provider.as_deref().unwrap_or(&request.agent),
                    fields.signature.as_deref().unwrap_or_default(),
                ) {
                    self.admission.finish(&fields.agent);
                    if let Err(fail_err) = self.store.fail_reservation(
                        &record.id,
                        Some(claimed.generation),
                        now,
                        Some("cannot record exec ownership".into()),
                    ) {
                        eprintln!("vivarium: cannot fail exec reservation: {fail_err}");
                    }
                    return Err(public_error(err));
                }
                let updated = self
                    .store
                    .ownership_fields(&fields.agent)
                    .map_err(public_error)?
                    .unwrap_or(fields);
                let mut value = exec_prepare_reply(
                    &agent_id,
                    &claimed.id,
                    updated.generation,
                    claimed.reserved_bytes,
                    updated.owner_nonce.clone().unwrap_or_default(),
                    token,
                    adapter,
                    request.io_mode.clone(),
                    updated.cgroup.clone().unwrap_or_default(),
                    &self.startup_slice,
                    &limits,
                );
                value["state"] = json!("claimed");
                Ok(value)
            }
            ReservationState::Rejected => Err(rejected_capacity_refusal(record)),
            ReservationState::Released | ReservationState::Failed | ReservationState::Expired => {
                Err(RpcError::domain(format!(
                    "exec reservation already {}",
                    record.state.as_str()
                )))
            }
        }
    }

    /// D96: record the finished workload's cgroup peak into the
    /// shared history estimator (same signature space as `run`).
    /// Unreadable peak => no sample (never fabricate usage).
    pub(super) fn record_exec_history(&self, signature: Option<&str>, cgroup_rel: &str) {
        let Some(signature) = signature.filter(|s| !s.is_empty()) else {
            return;
        };
        let Some(path) = vivarium_sys::cgroup::absolute(cgroup_rel) else {
            return;
        };
        let Ok(text) = std::fs::read_to_string(path.join("memory.peak")) else {
            return;
        };
        let Ok(peak) = text.trim().parse::<u64>() else {
            return;
        };
        if peak == 0 {
            return;
        }
        let sample = crate::store::Sample {
            peak_bytes: peak,
            cpu_usec: 0,
            memory_source: crate::store::UsageSource::Cgroup,
            cpu_source: crate::store::UsageSource::Unknown,
        };
        if let Err(err) = self.store.sample(signature, &sample) {
            eprintln!("vivarium: cannot record exec history sample: {err}");
        }
    }

    /// Live exec/DaemonSpawn rows for `ls`/`top` (D96): additive
    /// rows built from reservation+ownership state; existing Agent
    /// rows and the 19-field AgentView shape are unchanged (D84).
    pub(super) fn exec_views(&self) -> Vec<AgentView> {
        let config = load_config(&self.paths.config, None).ok();
        let cores_available = self.backend.platform().cpu_cores();
        let make_view = |id: AgentId,
                         provider: String,
                         state: AgentState,
                         reserved: u64,
                         reason: Option<String>|
         -> AgentView {
            let provider_cfg = config.as_ref().and_then(|cfg| cfg.agents.get(&provider));
            AgentView {
                id,
                agent: provider,
                state,
                priority: vivarium_core::Priority::Interactive,
                memory_reserve_bytes: reserved,
                memory_max_bytes: provider_cfg
                    .and_then(|pc| pc.memory_max_mb)
                    .map(|mb| mb * MIB)
                    .unwrap_or(0),
                cpu_weight: provider_cfg.and_then(|pc| pc.cpu_weight),
                cpu_max: provider_cfg.and_then(|pc| {
                    pc.cpu_max
                        .as_ref()
                        .and_then(|max| max.cores().ok())
                        .and_then(|cores| cpu_quota(cores, cores_available).ok())
                }),
                resource_sources: vivarium_core::config::ResourceSources::default(),
                memory_mb: Metric::Unavailable,
                memory_peak_mb: Metric::Unavailable,
                cpu_percent: Metric::Unavailable,
                processes: Metric::Unavailable,
                pressure: None,
                outcome: None,
                reason,
                gate_position: None,
                lingering_build_count: 0,
                lingering_build_memory_mb: None,
            }
        };
        let mut views = Vec::new();
        if let Ok(rows) = self.store.in_place_ownerships() {
            for fields in rows {
                let reservation_id = format!("exec-{}", fields.agent.0);
                let Ok(Some(record)) = self.store.reservation(&reservation_id) else {
                    continue;
                };
                let state = match record.state {
                    vivarium_core::runtime_model::ReservationState::Active => AgentState::Running,
                    vivarium_core::runtime_model::ReservationState::Starting => {
                        AgentState::Starting
                    }
                    _ => AgentState::Queued,
                };
                let provider = fields.provider.clone().unwrap_or_else(|| "exec".to_owned());
                views.push(make_view(
                    fields.agent.clone(),
                    provider,
                    state,
                    record.reserved_bytes,
                    record.diagnostic.clone(),
                ));
            }
        }
        for worker in self.spawns.values() {
            if worker.finished {
                continue;
            }
            let provider = worker
                .pending
                .as_ref()
                .map(|pending| pending.request.agent.clone())
                .or_else(|| {
                    self.store
                        .ownership_fields(&worker.agent)
                        .ok()
                        .flatten()
                        .and_then(|fields| fields.provider)
                })
                .unwrap_or_else(|| "spawn".to_owned());
            let reserved = self
                .store
                .reservation(&worker.worker_id)
                .ok()
                .flatten()
                .map(|record| record.reserved_bytes)
                .unwrap_or(0);
            let state = if worker.pending.is_some() {
                AgentState::Queued
            } else {
                AgentState::Running
            };
            views.push(make_view(
                worker.agent.clone(),
                provider,
                state,
                reserved,
                None,
            ));
        }
        views
    }

    /// B1/M-3/F4 sweep: terminalize ownership-less or never-verified
    /// exec/spawn reservations past the grace bound (crash between
    /// create/claim/record, hung/SIGSTOPped wrapper). Positive
    /// evidence only: live identity keeps holding.
    /// Recorded cgroup path, or the path derived from the startup
    /// slice + unit when the row predates a successful recording
    /// (empty string). Used for end-evidence checks so an ended
    /// exec still releases promptly (D2a).
    fn effective_exec_cgroup(&self, fields: &crate::store::OwnershipFields) -> Option<String> {
        match fields.cgroup.as_deref() {
            Some(cgroup) if !cgroup.is_empty() => Some(cgroup.to_owned()),
            _ => vivarium_sys::cgroup::agent_scope_path(
                &self.startup_slice,
                &vivarium_sys::tmux::unit(&fields.agent),
            ),
        }
    }

    fn sweep_exec_leaks(&mut self) {
        const SWEEP_GRACE_S: i64 = 120;
        let now = chrono::Utc::now().timestamp();
        let rows = match self.store.reservations_in_states(&[
            vivarium_core::runtime_model::ReservationState::Queued,
            vivarium_core::runtime_model::ReservationState::Reserved,
            vivarium_core::runtime_model::ReservationState::Starting,
        ]) {
            Ok(rows) => rows,
            Err(err) => {
                eprintln!("vivarium: cannot scan reservations for sweep: {err}");
                return;
            }
        };
        for record in rows {
            let stale = record.updated_at + SWEEP_GRACE_S < now;
            if record.id.starts_with("spawn-") {
                if self.spawns.contains_key(&record.id) || !stale {
                    continue;
                }
                if let Err(err) = self.store.fail_reservation(
                    &record.id,
                    Some(record.generation),
                    now,
                    Some("spawn reservation without live worker".into()),
                ) {
                    eprintln!("vivarium: cannot fail orphaned spawn reservation: {err}");
                }
                continue;
            }
            let Some(agent_id) = record.id.strip_prefix("exec-") else {
                continue;
            };
            let agent = AgentId(agent_id.to_owned());
            let fields = self.store.ownership_fields(&agent).ok().flatten();
            let fail_it = match record.state {
                vivarium_core::runtime_model::ReservationState::Starting => match &fields {
                    None => stale,
                    Some(fields) => {
                        stale && fields.cgroup_inode.is_none() && !exec_identity_matches(fields)
                    }
                },
                vivarium_core::runtime_model::ReservationState::Queued
                | vivarium_core::runtime_model::ReservationState::Reserved => {
                    match &fields {
                        None => stale,
                        Some(fields) => {
                            // Fast path (D2): client pid positively gone
                            // on this boot AND scope empty/absent ->
                            // release without the grace. A live or
                            // preparing client (pid alive) never matches.
                            let effective = self.effective_exec_cgroup(fields);
                            let fast = exec_client_gone(fields)
                                && effective.as_deref().is_some_and(|group| {
                                    matches!(
                                        vivarium_sys::cgroup::populated_state_of(group),
                                        vivarium_sys::cgroup::PopulatedState::Empty
                                            | vivarium_sys::cgroup::PopulatedState::Absent
                                    )
                                });
                            fast || (stale && !exec_identity_matches(fields))
                        }
                    }
                }
                _ => false,
            };
            if fail_it {
                self.admission.cancel(&agent);
                self.admission.finish(&agent);
                // Frozen machine: Queued/Reserved terminalize via
                // Cancel (release); Starting via LaunchFailed.
                let result =
                    if record.state == vivarium_core::runtime_model::ReservationState::Starting {
                        self.store.fail_reservation(
                            &record.id,
                            Some(record.generation),
                            now,
                            Some("ownership-less exec reservation swept".into()),
                        )
                    } else {
                        let mut current = record.clone();
                        let mut released = Ok(current.clone());
                        for _ in 0..3 {
                            if current.state.is_terminal() {
                                break;
                            }
                            match self.store.release_reservation(
                                &record.id,
                                Some(current.generation),
                                now,
                            ) {
                                Ok(next) => current = next,
                                Err(err) => {
                                    released = Err(err);
                                    break;
                                }
                            }
                        }
                        released.map(|_| current)
                    };
                if let Err(err) = result {
                    eprintln!("vivarium: cannot terminalize leaked exec reservation: {err}");
                }
            }
        }
    }

    /// Daemon-side tracking of InPlaceExec workloads (1 s tick):
    /// activate a reservation once the workload identity (pid, start
    /// ticks, boot id, owner nonce in env) verifies in its scope
    /// cgroup, filling the cgroup inode; release the reservation only
    /// on positive end evidence from the backend.
    pub(super) fn reconcile_execs(&mut self) {
        self.sweep_exec_leaks();
        if self.last_prune_at == 0 || {
            let now = chrono::Utc::now().timestamp();
            now - self.last_prune_at >= 3600
        } {
            let now = chrono::Utc::now().timestamp();
            if let Err(err) = self.store.prune_terminal_exec_data(now) {
                eprintln!("vivarium: cannot prune terminal exec data: {err}");
            }
            self.last_prune_at = now;
        }
        let rows = match self.store.in_place_ownerships() {
            Ok(rows) => rows,
            Err(err) => {
                eprintln!("vivarium: cannot scan exec ownership rows: {err}");
                return;
            }
        };
        let now = chrono::Utc::now().timestamp();
        for fields in rows {
            let reservation_id = format!("exec-{}", fields.agent.0);
            let record = match self.store.reservation(&reservation_id) {
                Ok(Some(record)) => record,
                Ok(None) => continue,
                Err(err) => {
                    eprintln!("vivarium: cannot read exec reservation: {err}");
                    continue;
                }
            };
            if record.state.is_terminal() {
                continue;
            }
            let effective_cgroup = self.effective_exec_cgroup(&fields);
            if self.backend.exec_workload_ended(
                fields.root_pid.and_then(|pid| u32::try_from(pid).ok()),
                fields.root_start_ticks.map(|ticks| ticks as u64),
                fields.boot_id.as_deref(),
                effective_cgroup.as_deref(),
            ) {
                // Release: Active -> Released; Starting needs Stop
                // then Exit through the frozen machine.
                let mut current = record;
                for _ in 0..3 {
                    if current.state.is_terminal() {
                        break;
                    }
                    match self.store.release_reservation(
                        &reservation_id,
                        Some(current.generation),
                        now,
                    ) {
                        Ok(next) => current = next,
                        Err(err) => {
                            eprintln!("vivarium: cannot release exec reservation: {err}");
                            break;
                        }
                    }
                }
                if current.state.is_terminal() {
                    self.admission.finish(&fields.agent);
                    self.record_exec_history(
                        fields.signature.as_deref(),
                        fields.cgroup.as_deref().unwrap_or(""),
                    );
                    let event = Event {
                        ts: timestamp(),
                        agent: Some(fields.agent.clone()),
                        kind: "exec".into(),
                        from: None,
                        to: None,
                        reason: Some("workload_exit".into()),
                        mem_mb: None,
                        snapshot: None,
                        count: None,
                        errno: None,
                        admission_memory: None,
                        admission_total: None,
                        admission_fallback_reason: None,
                        diagnostic: None,
                    };
                    if let Err(err) = self.store.event(&event) {
                        eprintln!("vivarium: cannot record exec exit event: {err}");
                    }
                }
                continue;
            }
            // Still running: verify identity and activate/fill inode.
            if record.state == vivarium_core::runtime_model::ReservationState::Starting
                && exec_identity_matches(&fields)
            {
                let _ =
                    self.store
                        .activate_reservation(&reservation_id, Some(record.generation), now);
            }
            if fields.cgroup_inode.is_none() {
                if let (Some(pid), Some(ticks)) = (
                    fields.root_pid.and_then(|pid| u32::try_from(pid).ok()),
                    fields.root_start_ticks,
                ) {
                    if let Ok(Some(evidence)) = vivarium_sys::procfs::evidence(pid) {
                        if evidence.process.start_ticks == ticks as u64 {
                            if let Some(group) = &evidence.cgroup {
                                let unit = vivarium_sys::tmux::unit(&fields.agent);
                                if group.rsplit('/').next() == Some(unit.as_str()) {
                                    if let Some(inode) = vivarium_sys::cgroup::inode_of(group) {
                                        let _ = self.store.fill_in_place_cgroup(
                                            &fields.agent,
                                            group,
                                            inode,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
