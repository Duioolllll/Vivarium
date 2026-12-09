//! v0.2 runtime contract: placement, launch, I/O, ownership, reservations,
//! admission domains and memory pressure (ARCHITECTURE §2–§4, §2.11;
//! DECISIONS D43–D47, D62, D64–D69, D77).
//!
//! Pure types and pure functions only (Phase 1): nothing in this module is
//! wired into the daemon yet, and it changes no v0.1 behavior. The admission
//! formula is unchanged and applies per domain (D62):
//! `A - H - \sum_{i=1}^{n} \max(0,\ R_i - U_i) \ge R_{new}`

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

use crate::telemetry::MetricValue;

/// Where in the cgroup hierarchy a workload runs and who owns it
/// (ARCHITECTURE §2.1). Chosen from harness capability plus a probe of the
/// caller's cgroup environment, never from a harness name (D44).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Placement {
    /// Vivarium owns a scope under its own slice (v0.1 behavior).
    Standalone,
    /// Inside the harness-owned delegated cgroup, below
    /// `<host>/vivarium/workload`. The harness owns termination.
    Nested,
    /// An already-running process, observed only; never moved.
    Adopt,
}

impl Placement {
    /// Stable snake_case name (`standalone` / `nested` / `adopt`).
    pub fn as_str(self) -> &'static str {
        match self {
            Placement::Standalone => "standalone",
            Placement::Nested => "nested",
            Placement::Adopt => "adopt",
        }
    }
}

impl fmt::Display for Placement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How the workload process is created (ARCHITECTURE §2.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Launch {
    /// tmux pane created by the daemon (v0.1 Terminal mode).
    Terminal,
    /// The wrapper execs the real CLI with the same PID.
    InPlaceExec,
    /// The daemon creates the workload and passes the caller's fds to it.
    DaemonSpawn,
    /// No launch: the process is already running (Adopt).
    None,
}

impl Launch {
    /// Stable snake_case name.
    pub fn as_str(self) -> &'static str {
        match self {
            Launch::Terminal => "terminal",
            Launch::InPlaceExec => "in_place_exec",
            Launch::DaemonSpawn => "daemon_spawn",
            Launch::None => "none",
        }
    }
}

impl fmt::Display for Launch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What the provider process sees as its standard I/O (ARCHITECTURE §2.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IoMode {
    /// A terminal: tmux pane, inherited PTY, or a daemon-created PTY whose
    /// master fd is relayed by the client.
    Tty,
    /// Plain pipes inherited / fd-passed unchanged.
    Stdio,
}

impl IoMode {
    /// Stable snake_case name (`tty` / `stdio`).
    pub fn as_str(self) -> &'static str {
        match self {
            IoMode::Tty => "tty",
            IoMode::Stdio => "stdio",
        }
    }
}

impl fmt::Display for IoMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A validated Placement × Launch × I/O combination (ARCHITECTURE §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ExecutionMode {
    /// Placement axis.
    pub placement: Placement,
    /// Launch axis.
    pub launch: Launch,
    /// I/O axis.
    pub io_mode: IoMode,
}

impl ExecutionMode {
    /// Build and validate a combination; see [`validate_combination`].
    pub fn new(
        placement: Placement,
        launch: Launch,
        io_mode: IoMode,
    ) -> Result<Self, CombinationError> {
        validate_combination(placement, launch, io_mode)?;
        Ok(Self {
            placement,
            launch,
            io_mode,
        })
    }
}

/// A Placement × Launch × I/O triple outside the allowed matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid execution combination: placement={placement}, launch={launch}, io_mode={io_mode}")]
pub struct CombinationError {
    /// Requested placement.
    pub placement: Placement,
    /// Requested launch.
    pub launch: Launch,
    /// Requested I/O mode.
    pub io_mode: IoMode,
}

/// Enforce the ARCHITECTURE §2 allowed matrix:
///
/// - Standalone × {Terminal, InPlaceExec, DaemonSpawn}
/// - Nested × {InPlaceExec}
/// - Adopt × {None}
///
/// plus the I/O constraint that Terminal (a tmux pane) requires
/// [`IoMode::Tty`]. InPlaceExec inherits the caller's tty or stdio;
/// DaemonSpawn and Adopt accept either.
pub fn validate_combination(
    placement: Placement,
    launch: Launch,
    io_mode: IoMode,
) -> Result<(), CombinationError> {
    let allowed = match placement {
        Placement::Standalone => match launch {
            Launch::Terminal => io_mode == IoMode::Tty,
            Launch::InPlaceExec | Launch::DaemonSpawn => true,
            Launch::None => false,
        },
        Placement::Nested => launch == Launch::InPlaceExec,
        Placement::Adopt => launch == Launch::None,
    };
    if allowed {
        Ok(())
    } else {
        Err(CombinationError {
            placement,
            launch,
            io_mode,
        })
    }
}

/// What a harness declares about itself (ARCHITECTURE §2.9, D67). Strategy
/// selection reads these capabilities plus a cgroup probe, never the harness
/// name. Tier A wrappers declare them in the wrapper file; Tier B harnesses
/// send them with `harness.register`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessCapabilities {
    /// The harness tracks provider PIDs; forces InPlaceExec (PID preserved).
    pub tracks_pid: bool,
    /// The harness gives each provider a delegated cgroup (Nested candidate;
    /// the probe still decides).
    pub provides_delegated_cgroup: bool,
    /// The harness cleans up providers itself (default true; Nested
    /// termination responsibility).
    pub owns_termination: bool,
    /// Vivarium may terminate a Nested workload during eviction.
    pub accepts_vivarium_kill: bool,
    /// The harness handles `evict_requested` by cleaning up itself.
    pub evict_callback: bool,
    /// The harness accepts that a Vivarium-set `memory.max` OOM can end its
    /// whole scope (host unit `OOMPolicy`, D77/§2.11). Together with
    /// `accepts_vivarium_kill` this is required for Nested `memory.max`.
    pub accepts_scope_termination: bool,
    /// One process serves several logical sub-agents; measurement is per
    /// process and children are `unavailable`.
    pub shared_process_workers: bool,
    /// What the harness does with leftovers when it restarts.
    pub restart_policy: RestartPolicy,
    /// Environment variable carrying the harness session id, if any.
    pub session_id_env: Option<String>,
}

impl Default for HarnessCapabilities {
    /// Conservative Tier A defaults: `owns_termination` is true (§2.9),
    /// every opt-in capability is false, restart policy unknown.
    fn default() -> Self {
        Self {
            tracks_pid: false,
            provides_delegated_cgroup: false,
            owns_termination: true,
            accepts_vivarium_kill: false,
            evict_callback: false,
            accepts_scope_termination: false,
            shared_process_workers: false,
            restart_policy: RestartPolicy::Unknown,
            session_id_env: None,
        }
    }
}

impl HarnessCapabilities {
    /// D77/§2.11 opt-in check: a Nested workload leaf may carry
    /// `memory.max` only when the harness accepts both Vivarium kills and
    /// the scope-wide termination a hard-limit OOM can cause under its
    /// unit's `OOMPolicy`.
    pub fn allows_nested_memory_max(&self) -> bool {
        self.accepts_vivarium_kill && self.accepts_scope_termination
    }

    /// [`Self::allows_nested_memory_max`] as a refusal diagnostic.
    pub fn check_nested_memory_max(&self) -> Result<(), PlacementDiagnostic> {
        if self.allows_nested_memory_max() {
            Ok(())
        } else {
            Err(PlacementDiagnostic::HardLimitNotAccepted)
        }
    }
}

/// Pure check (D77/§2.11): Nested `memory.max` is allowed only when the
/// harness declared both `accepts_vivarium_kill` and
/// `accepts_scope_termination`. Otherwise the refusal is
/// [`PlacementDiagnostic::HardLimitNotAccepted`].
pub fn check_nested_memory_max(
    capabilities: &HarnessCapabilities,
) -> Result<(), PlacementDiagnostic> {
    capabilities.check_nested_memory_max()
}

/// How a harness treats leftover workers on restart (§2.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestartPolicy {
    /// The harness stops leftover workers when it restarts.
    KillsLeftovers,
    /// Leftover workers keep running across a harness restart.
    KeepsRunning,
    /// Not declared / unknown (Tier A wrappers, unregistered harnesses).
    #[default]
    Unknown,
}

/// CLI exit code for a placement refusal: EX_CONFIG (ARCHITECTURE §2.6, D55).
pub const CLI_REFUSAL_EXIT_CODE: i32 = 78;
/// CLI exit code when the daemon is unavailable: EX_TEMPFAIL (D55).
pub const CLI_DAEMON_UNAVAILABLE_EXIT_CODE: i32 = 75;

/// JSON-RPC error codes (ARCHITECTURE §8). `-32001` is the v0.1 BUSY code,
/// kept unchanged; `-32010..-32016` are new in v0.2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RpcErrorCode {
    /// Scheduler/ingress busy (v0.1, unchanged).
    Busy = -32001,
    /// Ownership proof did not match.
    Ownership = -32010,
    /// Lease token missing or wrong.
    Lease = -32011,
    /// Idempotency key reused with different parameters.
    IdempotencyConflict = -32012,
    /// Reservation does not fit capacity.
    Capacity = -32013,
    /// Operation not supported here.
    Unsupported = -32014,
    /// Placement refused; `data` carries the diagnostic codes.
    PlacementRefused = -32015,
    /// Accounting nodes would double-count (D62).
    AccountingOverlap = -32016,
}

impl RpcErrorCode {
    /// The numeric JSON-RPC error code.
    pub fn code(self) -> i32 {
        self as i32
    }

    /// Stable snake_case name.
    pub fn as_str(self) -> &'static str {
        match self {
            RpcErrorCode::Busy => "busy",
            RpcErrorCode::Ownership => "ownership",
            RpcErrorCode::Lease => "lease",
            RpcErrorCode::IdempotencyConflict => "idempotency_conflict",
            RpcErrorCode::Capacity => "capacity",
            RpcErrorCode::Unsupported => "unsupported",
            RpcErrorCode::PlacementRefused => "placement_refused",
            RpcErrorCode::AccountingOverlap => "accounting_overlap",
        }
    }
}

impl fmt::Display for RpcErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A placement refusal / runtime diagnostic (ARCHITECTURE §2.6, D69).
///
/// The stable string form ([`Self::code`], also used for `Display` and serde)
/// is the contract: CLI prints it on one stderr line with exit 78, RPC
/// returns it in `data` under `-32015` (or `-32016` for accounting overlap).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum PlacementDiagnostic {
    /// cgroup v1 hierarchy instead of unified cgroup v2.
    CgroupV1,
    /// The caller's cgroup is not delegated to it.
    NotDelegated,
    /// cgroup/files are owned by another UID or not writable.
    ForeignOwner,
    /// The delegated cgroup holds more than the caller's own process.
    NotSoleProcess,
    /// The cgroup is threaded, not a plain domain.
    ThreadedCgroup,
    /// A required controller is missing from `cgroup.controllers`
    /// (carries the controller name, e.g. `memory`).
    ControllerMissing(String),
    /// Enabling controllers in `cgroup.subtree_control` failed.
    ControllerEnableFailed,
    /// Runtime: a previously enabled controller disappeared.
    ControllerLost,
    /// Standalone would escape an ancestor's finite limit (D61).
    ParentLimitEscape,
    /// Accounting nodes are ancestor/descendant related (D62).
    AccountingOverlap,
    /// The executable is a Windows binary (`/mnt/<drive>/…`, PE header).
    WindowsBinary,
    /// No systemd user manager for a Standalone InPlaceExec scope.
    NoSystemdUser,
    /// Nested `memory.max` refused: the harness did not accept both
    /// `accepts_vivarium_kill` and `accepts_scope_termination` (D77).
    HardLimitNotAccepted,
    /// A domain's usage or limit could not be read; admission is refused
    /// fail-closed for that domain (D77/§2.11).
    DomainMetricsUnavailable,
}

impl PlacementDiagnostic {
    /// Stable diagnostic code, e.g. `not_delegated` or
    /// `controller_missing:memory`.
    pub fn code(&self) -> String {
        match self {
            PlacementDiagnostic::CgroupV1 => "cgroup_v1".into(),
            PlacementDiagnostic::NotDelegated => "not_delegated".into(),
            PlacementDiagnostic::ForeignOwner => "foreign_owner".into(),
            PlacementDiagnostic::NotSoleProcess => "not_sole_process".into(),
            PlacementDiagnostic::ThreadedCgroup => "threaded_cgroup".into(),
            PlacementDiagnostic::ControllerMissing(controller) => {
                format!("controller_missing:{controller}")
            }
            PlacementDiagnostic::ControllerEnableFailed => "controller_enable_failed".into(),
            PlacementDiagnostic::ControllerLost => "controller_lost".into(),
            PlacementDiagnostic::ParentLimitEscape => "parent_limit_escape".into(),
            PlacementDiagnostic::AccountingOverlap => "accounting_overlap".into(),
            PlacementDiagnostic::WindowsBinary => "windows_binary".into(),
            PlacementDiagnostic::NoSystemdUser => "no_systemd_user".into(),
            PlacementDiagnostic::HardLimitNotAccepted => "hard_limit_not_accepted".into(),
            PlacementDiagnostic::DomainMetricsUnavailable => "domain_metrics_unavailable".into(),
        }
    }

    /// Parse a stable code back into a diagnostic (inverse of [`Self::code`]).
    pub fn from_code(code: &str) -> Option<Self> {
        Some(match code {
            "cgroup_v1" => Self::CgroupV1,
            "not_delegated" => Self::NotDelegated,
            "foreign_owner" => Self::ForeignOwner,
            "not_sole_process" => Self::NotSoleProcess,
            "threaded_cgroup" => Self::ThreadedCgroup,
            "controller_enable_failed" => Self::ControllerEnableFailed,
            "controller_lost" => Self::ControllerLost,
            "parent_limit_escape" => Self::ParentLimitEscape,
            "accounting_overlap" => Self::AccountingOverlap,
            "windows_binary" => Self::WindowsBinary,
            "no_systemd_user" => Self::NoSystemdUser,
            "hard_limit_not_accepted" => Self::HardLimitNotAccepted,
            "domain_metrics_unavailable" => Self::DomainMetricsUnavailable,
            _ => {
                let controller = code.strip_prefix("controller_missing:")?;
                if controller.is_empty() {
                    return None;
                }
                Self::ControllerMissing(controller.to_string())
            }
        })
    }

    /// True for the runtime `controller_lost` diagnostic (not a probe refusal).
    pub fn is_runtime(&self) -> bool {
        matches!(self, Self::ControllerLost)
    }

    /// CLI exit code for this refusal: 78 (EX_CONFIG) for all diagnostics.
    /// Daemon absence is not a diagnostic; see
    /// [`CLI_DAEMON_UNAVAILABLE_EXIT_CODE`] (75).
    pub fn cli_exit_code(&self) -> i32 {
        CLI_REFUSAL_EXIT_CODE
    }

    /// JSON-RPC error code: `-32015` placement_refused, except accounting
    /// overlap which has its own `-32016` (ARCHITECTURE §8).
    pub fn rpc_error_code(&self) -> RpcErrorCode {
        match self {
            PlacementDiagnostic::AccountingOverlap => RpcErrorCode::AccountingOverlap,
            _ => RpcErrorCode::PlacementRefused,
        }
    }
}

impl fmt::Display for PlacementDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.code())
    }
}

impl Serialize for PlacementDiagnostic {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.code())
    }
}

impl<'de> Deserialize<'de> for PlacementDiagnostic {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::from_code(&text).ok_or_else(|| {
            serde::de::Error::custom(format!("unknown placement diagnostic: {text}"))
        })
    }
}

/// Proof for the Terminal leg (v0.1 triple match): SQLite record + tmux
/// session metadata owner token + /proc identity (pid, start ticks, cgroup,
/// parent chain) — ARCHITECTURE §3.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalOwnershipProof {
    /// Owner token stored in the tmux session metadata.
    pub owner_token: String,
    /// Pane (agent main process) PID.
    pub root_pid: u32,
    /// /proc/<pid>/stat start ticks (field 22).
    pub root_start_ticks: u64,
    /// cgroup v2 path relative to the cgroup root.
    pub cgroup: String,
    /// Verified ancestor PID chain of the pane process.
    pub ancestry: Vec<u32>,
}

/// Shared proof for the supervised-process legs: SQLite record (generation),
/// workload /proc identity, same boot_id, the Vivarium-created cgroup
/// path and inode, and the owner nonce in the workload environment (D47).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessOwnershipProof {
    /// SQLite generation of the ownership record.
    pub generation: u64,
    /// Owner nonce (`VIVARIUM_OWNER_NONCE`) expected in the workload env.
    pub owner_nonce: String,
    /// Boot id the process identity was recorded under.
    pub boot_id: String,
    /// Workload (or supervisor) PID.
    pub root_pid: u32,
    /// /proc/<pid>/stat start ticks (field 22).
    pub root_start_ticks: u64,
    /// Vivarium-created cgroup path (control boundary).
    pub cgroup: String,
    /// Inode of that cgroup directory.
    pub cgroup_inode: u64,
}

/// Identity-only proof for the Observed leg (Adopt): enough to judge "same
/// process" (§2.10), never enough to control it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedOwnershipProof {
    /// Adopted process PID.
    pub root_pid: u32,
    /// /proc/<pid>/stat start ticks (field 22).
    pub root_start_ticks: u64,
    /// Boot id the identity was recorded under.
    pub boot_id: String,
    /// The process's current cgroup path (not moved, not owned).
    pub cgroup: String,
    /// Inode of that cgroup directory.
    pub cgroup_inode: u64,
    /// Owning UID of the process.
    pub uid: u32,
}

/// Ownership leg (INV-6 as revised in §3, D47). A leg says which proof
/// elements must all match before Vivarium may control a workload; any
/// mismatch demotes the workload to observation only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnershipLeg {
    /// Standalone + Terminal: tmux triple match (v0.1).
    Terminal(TerminalOwnershipProof),
    /// Standalone + DaemonSpawn/Pty: supervisor under daemon control.
    Supervised(ProcessOwnershipProof),
    /// Standalone/Nested + InPlaceExec: workload exec'd in place.
    InPlace(ProcessOwnershipProof),
    /// Adopt: identity judgement only, no control.
    Observed(ObservedOwnershipProof),
}

impl OwnershipLeg {
    /// Stable snake_case leg name.
    pub fn as_str(&self) -> &'static str {
        match self {
            OwnershipLeg::Terminal(_) => "terminal",
            OwnershipLeg::Supervised(_) => "supervised",
            OwnershipLeg::InPlace(_) => "in_place",
            OwnershipLeg::Observed(_) => "observed",
        }
    }

    /// True when a fully matching proof authorizes control. Observed never
    /// controls; the other legs control only after their proof matches
    /// (the match itself is platform work, this type carries the evidence).
    pub fn can_control(&self) -> bool {
        !matches!(self, OwnershipLeg::Observed(_))
    }

    /// Root PID carried by the proof.
    pub fn root_pid(&self) -> u32 {
        match self {
            OwnershipLeg::Terminal(proof) => proof.root_pid,
            OwnershipLeg::Supervised(proof) | OwnershipLeg::InPlace(proof) => proof.root_pid,
            OwnershipLeg::Observed(proof) => proof.root_pid,
        }
    }

    /// Root start ticks carried by the proof.
    pub fn root_start_ticks(&self) -> u64 {
        match self {
            OwnershipLeg::Terminal(proof) => proof.root_start_ticks,
            OwnershipLeg::Supervised(proof) | OwnershipLeg::InPlace(proof) => {
                proof.root_start_ticks
            }
            OwnershipLeg::Observed(proof) => proof.root_start_ticks,
        }
    }
}

/// Who ended a workload (`ended_by`, ARCHITECTURE §2.7/§2.11, D64/D77).
/// Every termination is recorded; OOM outcomes distinguish Vivarium's own
/// hard limit (`oom`), the harness unit policy (`harness_oom_policy`), and
/// Vivarium eviction (`vivarium_evict`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndedBy {
    /// Vivarium stopped the workload (normal stop path).
    Vivarium,
    /// Vivarium evicted the workload under memory pressure.
    VivariumEvict,
    /// The harness ended its scope tree (`cgroup.kill` on its scope).
    Harness,
    /// The harness host scope ended under its unit `OOMPolicy` after a
    /// Nested workload OOM (D77).
    HarnessOomPolicy,
    /// The workload leaf itself was OOM-killed while the harness lived.
    Oom,
    /// The original owner of an Adopted process ended it.
    Owner,
    /// The workload process exited on its own.
    WorkloadExit,
    /// The harness vanished (lease lost) and the worker was closed out as
    /// harness_lost rather than controlled (§2.8).
    HarnessLost,
}

impl EndedBy {
    /// Stable snake_case name.
    pub fn as_str(self) -> &'static str {
        match self {
            EndedBy::Vivarium => "vivarium",
            EndedBy::VivariumEvict => "vivarium_evict",
            EndedBy::Harness => "harness",
            EndedBy::HarnessOomPolicy => "harness_oom_policy",
            EndedBy::Oom => "oom",
            EndedBy::Owner => "owner",
            EndedBy::WorkloadExit => "workload_exit",
            EndedBy::HarnessLost => "harness_lost",
        }
    }
}

impl fmt::Display for EndedBy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Shared reservation/worker state machine (ARCHITECTURE §4, D48).
/// `worker.start` is reserve + claim + launch over this same machine;
/// Reserved enters the admission ledger as `R_i` with `U_i = 0`, and claim
/// moves Reserved → Starting without adding a second reservation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReservationState {
    /// Requested, not yet queued for admission.
    Requested,
    /// Waiting for admission capacity.
    Queued,
    /// Admitted; the reservation holds `R_i` in every applicable domain.
    Reserved,
    /// Claimed; launch in progress, GO not yet given.
    Starting,
    /// Running.
    Active,
    /// Stop requested; waiting for confirmed exit.
    Stopping,
    /// Reservation released (finished, cancelled, or stopped).
    Released,
    /// Launch failed before GO.
    Failed,
    /// Evicted under pressure; returns to Queued for re-admission.
    Evicted,
    /// Waiting reservation whose domain lost capacity (A-10). Policy
    /// `wait` keeps it here until capacity returns; `reject` ends it.
    CapacityLost,
    /// Reserved but not claimed within its lease TTL.
    Expired,
    /// Refused at request time (over capacity with reject policy).
    Rejected,
}

impl ReservationState {
    /// Every state, for exhaustive contract checks.
    pub const ALL: [ReservationState; 12] = [
        ReservationState::Requested,
        ReservationState::Queued,
        ReservationState::Reserved,
        ReservationState::Starting,
        ReservationState::Active,
        ReservationState::Stopping,
        ReservationState::Released,
        ReservationState::Failed,
        ReservationState::Evicted,
        ReservationState::CapacityLost,
        ReservationState::Expired,
        ReservationState::Rejected,
    ];

    /// Stable snake_case name.
    pub fn as_str(self) -> &'static str {
        match self {
            ReservationState::Requested => "requested",
            ReservationState::Queued => "queued",
            ReservationState::Reserved => "reserved",
            ReservationState::Starting => "starting",
            ReservationState::Active => "active",
            ReservationState::Stopping => "stopping",
            ReservationState::Released => "released",
            ReservationState::Failed => "failed",
            ReservationState::Evicted => "evicted",
            ReservationState::CapacityLost => "capacity_lost",
            ReservationState::Expired => "expired",
            ReservationState::Rejected => "rejected",
        }
    }

    /// Terminal states have no outgoing transitions.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            ReservationState::Released
                | ReservationState::Failed
                | ReservationState::Expired
                | ReservationState::Rejected
        )
    }
}

/// Events that drive [`ReservationState`] (ARCHITECTURE §4 diagram).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReservationEvent {
    /// Enter the admission queue (Requested → Queued; Evicted → Queued is
    /// [`ReservationEvent::Requeue`]).
    Queue,
    /// Admission fits: Queued → Reserved.
    Admit,
    /// Refused over capacity: Requested/CapacityLost → Rejected.
    Reject,
    /// Caller cancelled: → Released.
    Cancel,
    /// Domain capacity fell below the waiting reservation (A-10).
    CapacityLost,
    /// Capacity fits again: CapacityLost → Queued.
    CapacityRestored,
    /// Lease holder claimed the reservation: Reserved → Starting.
    Claim,
    /// Launch succeeded and GO was given: Starting → Active.
    LaunchGo,
    /// Launch failed before GO: Starting → Failed.
    LaunchFailed,
    /// Stop requested: Starting → Stopping, Active → Released.
    Stop,
    /// Workload exit confirmed: Active/Stopping → Released.
    Exit,
    /// Evicted under pressure: Active → Evicted.
    Evict,
    /// Rejoin the queue after eviction: Evicted → Queued.
    Requeue,
    /// Lease TTL elapsed unclaimed: Reserved → Expired (§4: Active
    /// reservations are never TTL-released).
    LeaseExpired,
}

impl ReservationEvent {
    /// Every event, for exhaustive contract checks.
    pub const ALL: [ReservationEvent; 14] = [
        ReservationEvent::Queue,
        ReservationEvent::Admit,
        ReservationEvent::Reject,
        ReservationEvent::Cancel,
        ReservationEvent::CapacityLost,
        ReservationEvent::CapacityRestored,
        ReservationEvent::Claim,
        ReservationEvent::LaunchGo,
        ReservationEvent::LaunchFailed,
        ReservationEvent::Stop,
        ReservationEvent::Exit,
        ReservationEvent::Evict,
        ReservationEvent::Requeue,
        ReservationEvent::LeaseExpired,
    ];

    /// Stable snake_case name.
    pub fn as_str(self) -> &'static str {
        match self {
            ReservationEvent::Queue => "queue",
            ReservationEvent::Admit => "admit",
            ReservationEvent::Reject => "reject",
            ReservationEvent::Cancel => "cancel",
            ReservationEvent::CapacityLost => "capacity_lost",
            ReservationEvent::CapacityRestored => "capacity_restored",
            ReservationEvent::Claim => "claim",
            ReservationEvent::LaunchGo => "launch_go",
            ReservationEvent::LaunchFailed => "launch_failed",
            ReservationEvent::Stop => "stop",
            ReservationEvent::Exit => "exit",
            ReservationEvent::Evict => "evict",
            ReservationEvent::Requeue => "requeue",
            ReservationEvent::LeaseExpired => "lease_expired",
        }
    }
}

/// A state/event pair with no transition in the §4 machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid reservation transition: {from} --{event}--> (none)")]
pub struct InvalidTransition {
    /// State the event was applied to.
    pub from: ReservationState,
    /// Event that has no transition from `from`.
    pub event: ReservationEvent,
}

impl fmt::Display for ReservationState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Display for ReservationEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The §4 transition function:
/// `Requested → Queued → Reserved → Starting → Active → Released`, with
/// cancel, lease expiry, capacity loss, launch failure, stop and evict
/// edges exactly as drawn in ARCHITECTURE §4. Anything else is
/// [`InvalidTransition`].
pub fn reservation_transition(
    from: ReservationState,
    event: ReservationEvent,
) -> Result<ReservationState, InvalidTransition> {
    use ReservationEvent as E;
    use ReservationState as S;
    let next = match (from, event) {
        (S::Requested, E::Queue) => S::Queued,
        (S::Requested, E::Reject) => S::Rejected,
        (S::Requested, E::Cancel) => S::Released,
        (S::Queued, E::Admit) => S::Reserved,
        (S::Queued, E::Cancel) => S::Released,
        (S::Queued, E::CapacityLost) => S::CapacityLost,
        (S::CapacityLost, E::CapacityRestored) => S::Queued,
        (S::CapacityLost, E::Cancel) => S::Released,
        (S::CapacityLost, E::Reject) => S::Rejected,
        (S::Reserved, E::Claim) => S::Starting,
        (S::Reserved, E::Cancel) => S::Released,
        (S::Reserved, E::LeaseExpired) => S::Expired,
        (S::Starting, E::LaunchGo) => S::Active,
        (S::Starting, E::LaunchFailed) => S::Failed,
        (S::Starting, E::Stop) => S::Stopping,
        (S::Active, E::Exit) => S::Released,
        (S::Active, E::Stop) => S::Released,
        (S::Active, E::Evict) => S::Evicted,
        (S::Stopping, E::Exit) => S::Released,
        (S::Evicted, E::Requeue) => S::Queued,
        _ => {
            return Err(InvalidTransition { from, event });
        }
    };
    Ok(next)
}

/// One admission domain in the cgroup tree (§2.2/§2.3): a cgroup (or the
/// host) with a measured available headroom `A_d` and headroom reserve
/// `H_d`. `A_d` already contains descendant usage because it is measured at
/// this cgroup (`limit - memory.current`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionDomain {
    /// Domain identifier (unique within one evaluation).
    pub id: String,
    /// Parent domain identifier, `None` for the root (host).
    pub parent_id: Option<String>,
    /// Measured available bytes `A_d` at this domain (may be negative when
    /// usage exceeds the limit, e.g. under `memory.high`).
    pub available_bytes: i128,
    /// Headroom bytes `H_d` reserved at this domain.
    pub headroom_bytes: i128,
}

/// An existing reservation as seen by [`admission_domains`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainReservation {
    /// Reservation identifier (diagnostics only).
    pub id: String,
    /// Domain the reservation's accounting node belongs to.
    pub domain_id: String,
    /// Accounting cgroup path; the single node this reservation is
    /// measured at (§2.3 rule 1).
    pub accounting_node: String,
    /// Reserved bytes `R_i`.
    pub reserved_bytes: u64,
    /// Measured used bytes `U_i` at the accounting node (exact readings
    /// only; approximate readings count as 0 in the caller, §2.10).
    pub used_bytes: u64,
}

/// A prospective reservation to admit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewReservation {
    /// Domain the new accounting node belongs to.
    pub domain_id: String,
    /// Accounting cgroup path of the new reservation.
    pub accounting_node: String,
    /// Requested reservation `R_new`.
    pub reserved_bytes: u64,
}

/// Per-domain budget produced by [`admission_domains`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainBudget {
    /// Domain this budget belongs to.
    pub domain_id: String,
    /// `A_d` used for this domain.
    pub available_bytes: i128,
    /// `H_d` used for this domain.
    pub headroom_bytes: i128,
    /// `\sum max(0, R_i - U_i)` over reservations under this domain.
    pub unused_reserved_bytes: i128,
    /// `A_d - H_d - unused_reserved_bytes`: room left for `R_new` here.
    pub budget_bytes: i128,
}

/// Result of [`admission_domains`]: one budget per applicable domain
/// (the new reservation's domain and its ancestors, leaf first), the
/// tightest budget, and whether `R_new` fits everywhere.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainAdmission {
    /// Budgets for the applicable domains, leaf domain first.
    pub budgets: Vec<DomainBudget>,
    /// Smallest `budget_bytes`: the binding (tightest) domain decides.
    pub tightest_budget_bytes: i128,
    /// True iff `tightest_budget_bytes >= R_new` in every applicable domain.
    pub fits: bool,
}

/// Errors from [`admission_domains`] input validation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AdmissionDomainsError {
    /// Two accounting nodes are equal or ancestor/descendant related (D62).
    #[error("accounting_overlap: {first} and {second} are ancestor/descendant accounting nodes")]
    AccountingOverlap {
        /// First accounting node involved.
        first: String,
        /// Second (overlapping) accounting node.
        second: String,
    },
    /// A referenced domain id does not exist.
    #[error("unknown admission domain: {0}")]
    UnknownDomain(String),
    /// The same domain id appears twice.
    #[error("duplicate admission domain: {0}")]
    DuplicateDomain(String),
    /// Parent links form a cycle.
    #[error("admission domain cycle at: {0}")]
    DomainCycle(String),
}

impl AdmissionDomainsError {
    /// The placement diagnostic for this error, when one exists.
    pub fn placement_diagnostic(&self) -> Option<PlacementDiagnostic> {
        match self {
            AdmissionDomainsError::AccountingOverlap { .. } => {
                Some(PlacementDiagnostic::AccountingOverlap)
            }
            _ => None,
        }
    }
}

/// True when `ancestor` is `node` itself or a path ancestor of it
/// (segment-wise, so `/a/b` is not an ancestor of `/a/bc`).
fn path_is_ancestor_or_equal(ancestor: &str, node: &str) -> bool {
    let ancestor = ancestor.trim_end_matches('/');
    let node = node.trim_end_matches('/');
    node == ancestor
        || (node.len() > ancestor.len()
            && node.starts_with(ancestor)
            && node.as_bytes().get(ancestor.len()) == Some(&b'/'))
}

/// Pure D62 accounting over a domain tree.
///
/// For the new reservation, every domain on the path from its domain to the
/// root applies `A - H - \sum_{i=1}^{n} \max(0,\ R_i - U_i) \ge R_{new}`
/// (verbatim formula) to the existing reservations under that domain
/// (itself and descendants in the tree); the tightest domain decides.
/// Reservations outside the new reservation's ancestor chain never count
/// (their usage is already inside `A_d` where measured, §2.3 rule 4).
///
/// If the new accounting node is equal to or ancestor/descendant-related to
/// an existing reservation's node — or two existing nodes relate that way —
/// the evaluation fails with `accounting_overlap` (§2.3 rule 2).
pub fn admission_domains(
    domains: &[AdmissionDomain],
    reservations: &[DomainReservation],
    new_reservation: &NewReservation,
) -> Result<DomainAdmission, AdmissionDomainsError> {
    // Index domains and validate the tree shape.
    let mut parent_of: std::collections::BTreeMap<&str, Option<&str>> =
        std::collections::BTreeMap::new();
    for domain in domains {
        if parent_of
            .insert(domain.id.as_str(), domain.parent_id.as_deref())
            .is_some()
        {
            return Err(AdmissionDomainsError::DuplicateDomain(domain.id.clone()));
        }
    }
    for domain in domains {
        if let Some(parent) = &domain.parent_id {
            if !parent_of.contains_key(parent.as_str()) {
                return Err(AdmissionDomainsError::UnknownDomain(parent.clone()));
            }
        }
    }
    // Ancestor chain (self first) for a domain, rejecting cycles/unknowns.
    fn chain<'a>(
        start: &str,
        parent_of: &std::collections::BTreeMap<&'a str, Option<&'a str>>,
    ) -> Result<Vec<String>, AdmissionDomainsError> {
        let mut ids: Vec<String> = Vec::new();
        let mut current: Option<&str> = Some(start);
        while let Some(id) = current {
            if ids.iter().any(|seen| seen == id) {
                return Err(AdmissionDomainsError::DomainCycle(id.to_string()));
            }
            match parent_of.get(id) {
                Some(parent) => {
                    ids.push(id.to_string());
                    current = *parent;
                }
                None => return Err(AdmissionDomainsError::UnknownDomain(id.to_string())),
            }
        }
        Ok(ids)
    }
    let new_chain = chain(&new_reservation.domain_id, &parent_of)?;
    let chain_of: std::collections::BTreeMap<&str, Vec<String>> = domains
        .iter()
        .map(|domain| Ok((domain.id.as_str(), chain(&domain.id, &parent_of)?)))
        .collect::<Result<_, AdmissionDomainsError>>()?;

    for reservation in reservations {
        if !parent_of.contains_key(reservation.domain_id.as_str()) {
            return Err(AdmissionDomainsError::UnknownDomain(
                reservation.domain_id.clone(),
            ));
        }
    }

    // §2.3 rule 2: no two accounting nodes may be ancestor/descendant
    // related (equality included: one reservation per accounting node).
    let mut nodes: Vec<&str> = reservations
        .iter()
        .map(|r| r.accounting_node.as_str())
        .collect();
    nodes.push(new_reservation.accounting_node.as_str());
    for (i, first) in nodes.iter().enumerate() {
        for second in &nodes[i + 1..] {
            if path_is_ancestor_or_equal(first, second) || path_is_ancestor_or_equal(second, first)
            {
                return Err(AdmissionDomainsError::AccountingOverlap {
                    first: (*first).to_string(),
                    second: (*second).to_string(),
                });
            }
        }
    }

    let mut budgets = Vec::with_capacity(new_chain.len());
    for domain_id in &new_chain {
        let domain = domains
            .iter()
            .find(|d| d.id == *domain_id)
            .expect("chain ids come from domains");
        // Reservations under this domain: their own chain passes through it.
        let unused: i128 = reservations
            .iter()
            .filter(|r| chain_of[r.domain_id.as_str()].contains(domain_id))
            .map(|r| {
                i128::from(r.reserved_bytes)
                    .saturating_sub(i128::from(r.used_bytes))
                    .max(0)
            })
            .sum();
        budgets.push(DomainBudget {
            domain_id: (*domain_id).to_string(),
            available_bytes: domain.available_bytes,
            headroom_bytes: domain.headroom_bytes,
            unused_reserved_bytes: unused,
            budget_bytes: domain.available_bytes - domain.headroom_bytes - unused,
        });
    }
    let tightest_budget_bytes = budgets
        .iter()
        .map(|b| b.budget_bytes)
        .min()
        .expect("chain is non-empty");
    Ok(DomainAdmission {
        fits: tightest_budget_bytes >= i128::from(new_reservation.reserved_bytes),
        budgets,
        tightest_budget_bytes,
    })
}

/// One cgroup limit reading for pressure evaluation (§2.11): finite,
/// the literal `max` (unlimited), or unreadable.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "value")]
pub enum LimitReading {
    /// A finite byte limit.
    Finite(u64),
    /// The cgroup reports `max` (no limit).
    Unlimited,
    /// The limit could not be read.
    Unavailable {
        /// Why the limit is unavailable.
        reason: String,
    },
}

impl LimitReading {
    /// The finite limit, if this reading is finite.
    pub fn finite(&self) -> Option<u64> {
        match self {
            LimitReading::Finite(bytes) => Some(*bytes),
            _ => None,
        }
    }

    /// True when the limit could not be read.
    pub fn is_unavailable(&self) -> bool {
        matches!(self, LimitReading::Unavailable { .. })
    }
}

/// Deltas of `memory.events` counters since the previous tick (§2.11).
/// A delta of 0 means "no new event"; unavailable means not sampled/readable.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryEventDeltas {
    /// `high` events (throttling at `memory.high`).
    pub high: MetricValue<u64>,
    /// `max` events (reclaim failing at the hard limit).
    pub max: MetricValue<u64>,
    /// `oom` events.
    pub oom: MetricValue<u64>,
    /// `oom_kill` events (used by OOM cleanup classification, §2.11).
    pub oom_kill: MetricValue<u64>,
}

impl Default for MemoryEventDeltas {
    /// All counters unsampled (`unavailable`), never fabricated zeros.
    fn default() -> Self {
        Self {
            high: MetricValue::unavailable("not sampled"),
            max: MetricValue::unavailable("not sampled"),
            oom: MetricValue::unavailable("not sampled"),
            oom_kill: MetricValue::unavailable("not sampled"),
        }
    }
}

/// The §2.11 readings of one domain at one tick. Usage/limit readings are
/// admission-critical; PSI and event readings only raise the level when
/// present (PSI unavailable explicitly does not block judgement, §2.11).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DomainMemoryReadings {
    /// `memory.current` bytes.
    pub memory_current_bytes: MetricValue<u64>,
    /// `memory.high` limit.
    pub memory_high: LimitReading,
    /// `memory.max` limit.
    pub memory_max: LimitReading,
    /// `memory.events` deltas since the previous tick.
    pub events: MemoryEventDeltas,
    /// `memory.pressure` `some` avg10 (percent).
    pub psi_some_avg10: MetricValue<f64>,
    /// `memory.pressure` `full` avg10 (percent).
    pub psi_full_avg10: MetricValue<f64>,
}

/// Pressure level of one domain (§2.11). `Unknown` is fail-closed: usage or
/// limit unreadable, so admission for that domain must refuse
/// ([`PlacementDiagnostic::DomainMetricsUnavailable`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PressureLevel {
    /// Comfortable headroom.
    Normal,
    /// Free < 20% of the effective limit, or PSI some avg10 ≥ 10.
    Elevated,
    /// Free < 10%, `memory.events.high` increased, or PSI full avg10 ≥ 5.
    High,
    /// Free < 5%, `memory.events.max` increased, or recovery failed while High.
    Critical,
    /// Usage or limit unavailable; admission refuses for this domain.
    Unknown,
}

impl PressureLevel {
    /// Stable snake_case name.
    pub fn as_str(self) -> &'static str {
        match self {
            PressureLevel::Normal => "normal",
            PressureLevel::Elevated => "elevated",
            PressureLevel::High => "high",
            PressureLevel::Critical => "critical",
            PressureLevel::Unknown => "unknown",
        }
    }

    /// False for Unknown (fail-closed) and for Elevated and above, where
    /// §2.11 already restricts new admissions to the domain.
    pub fn allows_new_admission(self) -> bool {
        matches!(self, PressureLevel::Normal)
    }
}

impl fmt::Display for PressureLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Extra-tick context the readings alone cannot express (§2.11 response
/// order steps 3–7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PressureContext {
    /// Steps 3–4 (reclaim, `memory.high` throttle) were attempted while
    /// High and headroom did not recover.
    pub recovery_failed: bool,
    /// Step 7 is explicitly allowed for this workload (harness declared
    /// `accepts_vivarium_kill`, within `<host>/vivarium/workload`).
    pub termination_allowed: bool,
}

/// Assessed pressure of one domain: the level plus, at Critical without a
/// permitted termination, the `critical_unresolved` status (§2.11: Vivarium
/// stops at step 6 and reports `critical_unresolved`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PressureStatus {
    /// Assessed level.
    pub level: PressureLevel,
    /// True when Critical, recovery already failed, and Vivarium may not
    /// terminate the workload (step 7 not allowed).
    pub critical_unresolved: bool,
}

impl PressureStatus {
    /// Status name: `critical_unresolved` when unresolved, else the level.
    pub fn status_name(&self) -> &'static str {
        if self.critical_unresolved {
            "critical_unresolved"
        } else {
            self.level.as_str()
        }
    }

    /// Whether new admissions may proceed into this domain (see
    /// [`PressureLevel::allows_new_admission`]).
    pub fn allows_new_admission(&self) -> bool {
        self.level.allows_new_admission()
    }
}

/// Effective finite limit kind after combining `memory.high`/`memory.max`.
enum EffectiveLimit {
    /// Lowest finite limit among the readings.
    Finite(u64),
    /// Both readings are `max` (known unlimited): ratios do not apply.
    Unlimited,
    /// A usage/limit reading needed for the ratio is unavailable.
    Unknown,
}

fn effective_limit(readings: &DomainMemoryReadings) -> EffectiveLimit {
    // §2.11: an unreadable limit makes the effective limit unknown — the
    // unreadable side could be the tighter one, so fail closed.
    if readings.memory_high.is_unavailable() || readings.memory_max.is_unavailable() {
        return EffectiveLimit::Unknown;
    }
    match (readings.memory_high.finite(), readings.memory_max.finite()) {
        (Some(high), Some(max)) => EffectiveLimit::Finite(high.min(max)),
        (Some(limit), None) | (None, Some(limit)) => EffectiveLimit::Finite(limit),
        (None, None) => EffectiveLimit::Unlimited,
    }
}

/// Pure §2.11 level mapping from one domain's readings.
///
/// Entry conditions (any one raises to that level; highest wins):
/// - Elevated: free < 20% of effective limit, or PSI some avg10 ≥ 10.
/// - High: free < 10%, `memory.events.high` delta > 0, or PSI full avg10 ≥ 5.
/// - Critical: free < 5%, `memory.events.max` delta > 0.
///
/// (The third Critical condition — recovery failure while High — needs tick
/// history and lives in [`pressure_status`].)
/// Usage unavailable, or either limit unavailable, yields
/// [`PressureLevel::Unknown`]. PSI/events unavailable never yield Unknown;
/// they simply contribute no signal.
pub fn pressure_level(readings: &DomainMemoryReadings) -> PressureLevel {
    let Some(current) = readings.memory_current_bytes.as_value() else {
        return PressureLevel::Unknown;
    };
    let mut level = PressureLevel::Normal;
    let mut raise = |candidate: PressureLevel| {
        if candidate > level {
            level = candidate;
        }
    };
    match effective_limit(readings) {
        EffectiveLimit::Unknown => return PressureLevel::Unknown,
        EffectiveLimit::Unlimited => {}
        EffectiveLimit::Finite(limit) => {
            if limit == 0 {
                return PressureLevel::Critical;
            }
            let free = i128::from(limit) - i128::from(*current);
            let limit = i128::from(limit);
            if free * 100 < 5 * limit {
                raise(PressureLevel::Critical);
            } else if free * 100 < 10 * limit {
                raise(PressureLevel::High);
            } else if free * 100 < 20 * limit {
                raise(PressureLevel::Elevated);
            }
        }
    }
    if matches!(readings.events.max.as_value(), Some(delta) if *delta > 0) {
        raise(PressureLevel::Critical);
    }
    if matches!(readings.events.high.as_value(), Some(delta) if *delta > 0) {
        raise(PressureLevel::High);
    }
    if matches!(readings.psi_some_avg10.as_value(), Some(avg) if *avg >= 10.0) {
        raise(PressureLevel::Elevated);
    }
    if matches!(readings.psi_full_avg10.as_value(), Some(avg) if *avg >= 5.0) {
        raise(PressureLevel::High);
    }
    level
}

/// Full §2.11 assessment including the recovery-failure Critical row and
/// the `critical_unresolved` status.
pub fn pressure_status(
    readings: &DomainMemoryReadings,
    context: PressureContext,
) -> PressureStatus {
    let base = pressure_level(readings);
    let level = if context.recovery_failed && base == PressureLevel::High {
        PressureLevel::Critical
    } else {
        base
    };
    PressureStatus {
        level,
        critical_unresolved: level == PressureLevel::Critical
            && context.recovery_failed
            && !context.termination_allowed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- combination matrix --------------------------------------------

    #[test]
    fn combination_matrix_matches_architecture_section_2() {
        let allowed = |p: Placement, l: Launch, io: IoMode| -> bool {
            matches!(
                (p, l),
                (Placement::Standalone, Launch::Terminal)
                    | (Placement::Standalone, Launch::InPlaceExec)
                    | (Placement::Standalone, Launch::DaemonSpawn)
                    | (Placement::Nested, Launch::InPlaceExec)
                    | (Placement::Adopt, Launch::None)
            ) && !(l == Launch::Terminal && io != IoMode::Tty)
        };
        let (mut ok_count, mut err_count) = (0, 0);
        for placement in [Placement::Standalone, Placement::Nested, Placement::Adopt] {
            for launch in [
                Launch::Terminal,
                Launch::InPlaceExec,
                Launch::DaemonSpawn,
                Launch::None,
            ] {
                for io in [IoMode::Tty, IoMode::Stdio] {
                    let result = validate_combination(placement, launch, io);
                    if allowed(placement, launch, io) {
                        ok_count += 1;
                        assert_eq!(result, Ok(()), "{placement} {launch} {io}");
                        assert!(ExecutionMode::new(placement, launch, io).is_ok());
                    } else {
                        err_count += 1;
                        assert_eq!(
                            result,
                            Err(CombinationError {
                                placement,
                                launch,
                                io_mode: io
                            }),
                            "{placement} {launch} {io}"
                        );
                    }
                }
            }
        }
        assert_eq!((ok_count, err_count), (9, 15));
    }

    #[test]
    fn terminal_requires_tty_and_nested_requires_in_place() {
        assert!(validate_combination(Placement::Standalone, Launch::Terminal, IoMode::Tty).is_ok());
        assert!(
            validate_combination(Placement::Standalone, Launch::Terminal, IoMode::Stdio).is_err()
        );
        assert!(
            validate_combination(Placement::Nested, Launch::DaemonSpawn, IoMode::Stdio).is_err()
        );
        assert!(validate_combination(Placement::Adopt, Launch::Terminal, IoMode::Tty).is_err());
    }

    // ---- diagnostics -----------------------------------------------------

    fn all_diagnostics() -> Vec<PlacementDiagnostic> {
        vec![
            PlacementDiagnostic::CgroupV1,
            PlacementDiagnostic::NotDelegated,
            PlacementDiagnostic::ForeignOwner,
            PlacementDiagnostic::NotSoleProcess,
            PlacementDiagnostic::ThreadedCgroup,
            PlacementDiagnostic::ControllerMissing("memory".into()),
            PlacementDiagnostic::ControllerMissing("cpu".into()),
            PlacementDiagnostic::ControllerEnableFailed,
            PlacementDiagnostic::ControllerLost,
            PlacementDiagnostic::ParentLimitEscape,
            PlacementDiagnostic::AccountingOverlap,
            PlacementDiagnostic::WindowsBinary,
            PlacementDiagnostic::NoSystemdUser,
            PlacementDiagnostic::HardLimitNotAccepted,
            PlacementDiagnostic::DomainMetricsUnavailable,
        ]
    }

    #[test]
    fn diagnostic_codes_are_stable_and_round_trip() {
        let expected = [
            "cgroup_v1",
            "not_delegated",
            "foreign_owner",
            "not_sole_process",
            "threaded_cgroup",
            "controller_missing:memory",
            "controller_missing:cpu",
            "controller_enable_failed",
            "controller_lost",
            "parent_limit_escape",
            "accounting_overlap",
            "windows_binary",
            "no_systemd_user",
            "hard_limit_not_accepted",
            "domain_metrics_unavailable",
        ];
        for (diag, code) in all_diagnostics().into_iter().zip(expected) {
            assert_eq!(diag.code(), code);
            assert_eq!(diag.to_string(), code);
            assert_eq!(PlacementDiagnostic::from_code(code), Some(diag.clone()));
            assert_eq!(serde_json::to_string(&diag).unwrap(), format!("\"{code}\""));
            let back: PlacementDiagnostic = serde_json::from_str(&format!("\"{code}\"")).unwrap();
            assert_eq!(back, diag);
        }
        assert_eq!(PlacementDiagnostic::from_code("bogus"), None);
        assert_eq!(PlacementDiagnostic::from_code("controller_missing:"), None);
        assert_eq!(PlacementDiagnostic::from_code("controller_missing"), None);
    }

    #[test]
    fn diagnostic_cli_and_rpc_mapping() {
        assert_eq!(CLI_REFUSAL_EXIT_CODE, 78);
        assert_eq!(CLI_DAEMON_UNAVAILABLE_EXIT_CODE, 75);
        for diag in all_diagnostics() {
            assert_eq!(diag.cli_exit_code(), 78);
            let expected = if diag == PlacementDiagnostic::AccountingOverlap {
                RpcErrorCode::AccountingOverlap
            } else {
                RpcErrorCode::PlacementRefused
            };
            assert_eq!(diag.rpc_error_code(), expected);
        }
        assert_eq!(RpcErrorCode::AccountingOverlap.code(), -32016);
        assert_eq!(RpcErrorCode::PlacementRefused.code(), -32015);
        assert_eq!(RpcErrorCode::Unsupported.code(), -32014);
        assert_eq!(RpcErrorCode::Capacity.code(), -32013);
        assert_eq!(RpcErrorCode::IdempotencyConflict.code(), -32012);
        assert_eq!(RpcErrorCode::Lease.code(), -32011);
        assert_eq!(RpcErrorCode::Ownership.code(), -32010);
        assert_eq!(RpcErrorCode::Busy.code(), -32001);
        assert!(PlacementDiagnostic::ControllerLost.is_runtime());
        assert!(!PlacementDiagnostic::NotDelegated.is_runtime());
    }

    // ---- harness capabilities / nested memory.max ------------------------

    #[test]
    fn harness_capability_defaults_match_section_2_9() {
        let caps = HarnessCapabilities::default();
        assert!(caps.owns_termination);
        assert!(!caps.tracks_pid);
        assert!(!caps.provides_delegated_cgroup);
        assert!(!caps.accepts_vivarium_kill);
        assert!(!caps.evict_callback);
        assert!(!caps.accepts_scope_termination);
        assert!(!caps.shared_process_workers);
        assert_eq!(caps.restart_policy, RestartPolicy::Unknown);
        assert_eq!(caps.session_id_env, None);
    }

    #[test]
    fn nested_memory_max_requires_both_opt_ins() {
        for (kill, scope, expected) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (true, true, true),
        ] {
            let caps = HarnessCapabilities {
                accepts_vivarium_kill: kill,
                accepts_scope_termination: scope,
                ..HarnessCapabilities::default()
            };
            assert_eq!(caps.allows_nested_memory_max(), expected, "{kill} {scope}");
            assert_eq!(check_nested_memory_max(&caps).is_ok(), expected);
            if !expected {
                assert_eq!(
                    check_nested_memory_max(&caps),
                    Err(PlacementDiagnostic::HardLimitNotAccepted)
                );
            }
        }
    }

    // ---- ownership / ended_by --------------------------------------------

    fn process_proof() -> ProcessOwnershipProof {
        ProcessOwnershipProof {
            generation: 3,
            owner_nonce: "nonce".into(),
            boot_id: "boot-1".into(),
            root_pid: 4242,
            root_start_ticks: 99,
            cgroup: "app.slice/vivarium.slice/agent-a.scope/workload".into(),
            cgroup_inode: 1234,
        }
    }

    #[test]
    fn ownership_legs_carry_d47_proof_and_control_rights() {
        let terminal = OwnershipLeg::Terminal(TerminalOwnershipProof {
            owner_token: "tok".into(),
            root_pid: 10,
            root_start_ticks: 5,
            cgroup: "vivarium.slice/agent-a.scope/pane".into(),
            ancestry: vec![1, 10],
        });
        let supervised = OwnershipLeg::Supervised(process_proof());
        let in_place = OwnershipLeg::InPlace(process_proof());
        let observed = OwnershipLeg::Observed(ObservedOwnershipProof {
            root_pid: 77,
            root_start_ticks: 8,
            boot_id: "boot-1".into(),
            cgroup: "user.slice/session.scope".into(),
            cgroup_inode: 42,
            uid: 1000,
        });
        assert!(terminal.can_control() && supervised.can_control() && in_place.can_control());
        assert!(!observed.can_control());
        assert_eq!(terminal.as_str(), "terminal");
        assert_eq!(supervised.as_str(), "supervised");
        assert_eq!(in_place.as_str(), "in_place");
        assert_eq!(observed.as_str(), "observed");
        assert_eq!((terminal.root_pid(), terminal.root_start_ticks()), (10, 5));
        assert_eq!((observed.root_pid(), observed.root_start_ticks()), (77, 8));
        for leg in [terminal, supervised, in_place, observed] {
            let text = serde_json::to_string(&leg).unwrap();
            let back: OwnershipLeg = serde_json::from_str(&text).unwrap();
            assert_eq!(back, leg);
        }
        let text = serde_json::to_string(&OwnershipLeg::InPlace(process_proof())).unwrap();
        assert!(text.starts_with("{\"in_place\":"));
        assert!(text.contains("\"generation\":3"));
        assert!(text.contains("\"cgroup_inode\":1234"));
    }

    #[test]
    fn ended_by_names_cover_the_required_set() {
        let cases = [
            (EndedBy::Vivarium, "vivarium"),
            (EndedBy::VivariumEvict, "vivarium_evict"),
            (EndedBy::Harness, "harness"),
            (EndedBy::HarnessOomPolicy, "harness_oom_policy"),
            (EndedBy::Oom, "oom"),
            (EndedBy::Owner, "owner"),
            (EndedBy::WorkloadExit, "workload_exit"),
            (EndedBy::HarnessLost, "harness_lost"),
        ];
        for (ended_by, name) in cases {
            assert_eq!(ended_by.as_str(), name);
            assert_eq!(ended_by.to_string(), name);
            assert_eq!(
                serde_json::to_string(&ended_by).unwrap(),
                format!("\"{name}\"")
            );
        }
    }

    // ---- reservation state machine ----------------------------------------

    #[test]
    fn reservation_machine_accepts_exactly_the_section_4_edges() {
        use ReservationEvent as E;
        use ReservationState as S;
        let allowed: &[(S, E, S)] = &[
            (S::Requested, E::Queue, S::Queued),
            (S::Requested, E::Reject, S::Rejected),
            (S::Requested, E::Cancel, S::Released),
            (S::Queued, E::Admit, S::Reserved),
            (S::Queued, E::Cancel, S::Released),
            (S::Queued, E::CapacityLost, S::CapacityLost),
            (S::CapacityLost, E::CapacityRestored, S::Queued),
            (S::CapacityLost, E::Cancel, S::Released),
            (S::CapacityLost, E::Reject, S::Rejected),
            (S::Reserved, E::Claim, S::Starting),
            (S::Reserved, E::Cancel, S::Released),
            (S::Reserved, E::LeaseExpired, S::Expired),
            (S::Starting, E::LaunchGo, S::Active),
            (S::Starting, E::LaunchFailed, S::Failed),
            (S::Starting, E::Stop, S::Stopping),
            (S::Active, E::Exit, S::Released),
            (S::Active, E::Stop, S::Released),
            (S::Active, E::Evict, S::Evicted),
            (S::Stopping, E::Exit, S::Released),
            (S::Evicted, E::Requeue, S::Queued),
        ];
        for from in S::ALL {
            for event in E::ALL {
                let expected = allowed
                    .iter()
                    .find(|(f, e, _)| *f == from && *e == event)
                    .map(|(_, _, to)| *to);
                match (reservation_transition(from, event), expected) {
                    (Ok(to), Some(want)) => assert_eq!(to, want, "{from} --{event}"),
                    (Err(err), None) => {
                        assert_eq!(err.from, from);
                        assert_eq!(err.event, event);
                    }
                    (other, want) => panic!("{from} --{event}: got {other:?}, want {want:?}"),
                }
            }
        }
        // Named §4 invariants, spelled out:
        assert!(reservation_transition(S::Active, E::LeaseExpired).is_err());
        assert!(reservation_transition(S::Reserved, E::Claim).is_ok());
        assert!(S::Released.is_terminal() && S::Expired.is_terminal() && S::Rejected.is_terminal());
        assert!(S::Failed.is_terminal());
        assert!(!S::Evicted.is_terminal() && !S::CapacityLost.is_terminal());
    }

    // ---- admission domains (D62) ------------------------------------------

    fn domain(id: &str, parent: Option<&str>, a: i128, h: i128) -> AdmissionDomain {
        AdmissionDomain {
            id: id.into(),
            parent_id: parent.map(str::to_string),
            available_bytes: a,
            headroom_bytes: h,
        }
    }

    fn reservation(id: &str, domain_id: &str, node: &str, r: u64, u: u64) -> DomainReservation {
        DomainReservation {
            id: id.into(),
            domain_id: domain_id.into(),
            accounting_node: node.into(),
            reserved_bytes: r,
            used_bytes: u,
        }
    }

    fn new_reservation(domain_id: &str, node: &str, r: u64) -> NewReservation {
        NewReservation {
            domain_id: domain_id.into(),
            accounting_node: node.into(),
            reserved_bytes: r,
        }
    }

    /// Tree: host -> app.slice -> harness scope -> workload leaf, plus a
    /// sibling branch host -> other.slice.
    fn tree() -> Vec<AdmissionDomain> {
        vec![
            domain("host", None, 10_000, 1_000),
            domain("slice", Some("host"), 8_000, 500),
            domain("harness", Some("slice"), 4_000, 200),
            domain("leaf", Some("harness"), 2_000, 100),
            domain("other", Some("host"), 9_000, 100),
        ]
    }

    #[test]
    fn admission_domains_applies_formula_per_domain_tightest_wins() {
        let domains = tree();
        let reservations = vec![
            reservation("r-leaf", "leaf", "/h/v/workload/a", 800, 300), // unused 500
            reservation("r-sibling", "other", "/other/b", 5_000, 0),    // outside chain
        ];
        let result = admission_domains(
            &domains,
            &reservations,
            &new_reservation("leaf", "/h/v/workload/new", 1_400),
        )
        .unwrap();
        // leaf: 2000-100-500=1400; harness: 4000-200-500=3300;
        // slice: 8000-500-500=7000; host: 10000-1000-500=8500 (sibling excluded below host? no:
        // sibling IS under host, so host unused = 500 + 5000 = 5500 -> budget 3500)
        let budgets: Vec<(&str, i128)> = result
            .budgets
            .iter()
            .map(|b| (b.domain_id.as_str(), b.budget_bytes))
            .collect();
        assert_eq!(
            budgets,
            vec![
                ("leaf", 1400),
                ("harness", 3300),
                ("slice", 7000),
                ("host", 3500),
            ]
        );
        assert_eq!(result.budgets[0].unused_reserved_bytes, 500);
        assert_eq!(result.tightest_budget_bytes, 1400);
        assert!(result.fits, "1400 >= 1400 boundary fits");
        let too_big = admission_domains(
            &domains,
            &reservations,
            &new_reservation("leaf", "/h/v/workload/new", 1_401),
        )
        .unwrap();
        assert!(!too_big.fits);
        assert_eq!(too_big.tightest_budget_bytes, 1400);
    }

    #[test]
    fn admission_domains_parent_can_be_tighter_than_leaf() {
        let domains = vec![
            domain("host", None, 100_000, 0),
            domain("parent", Some("host"), 1_000, 900), // 100 free before reservations
            domain("leaf", Some("parent"), 100_000, 0),
        ];
        let result =
            admission_domains(&domains, &[], &new_reservation("leaf", "/leaf/w", 101)).unwrap();
        assert_eq!(result.tightest_budget_bytes, 100);
        assert!(!result.fits);
        let fits =
            admission_domains(&domains, &[], &new_reservation("leaf", "/leaf/w", 100)).unwrap();
        assert!(fits.fits);
    }

    #[test]
    fn admission_domains_clamps_usage_above_reservation_to_zero() {
        let domains = vec![domain("host", None, 1_000, 100)];
        let reservations = vec![reservation("r", "host", "/a", 100, 900)];
        let result =
            admission_domains(&domains, &reservations, &new_reservation("host", "/b", 900))
                .unwrap();
        assert_eq!(result.budgets[0].unused_reserved_bytes, 0);
        assert_eq!(result.tightest_budget_bytes, 900);
        assert!(result.fits);
    }

    #[test]
    fn admission_domains_rejects_accounting_overlap() {
        let domains = tree();
        let existing = vec![reservation("r", "leaf", "/h/v/workload", 10, 0)];
        // New node inside the existing node.
        let err = admission_domains(
            &domains,
            &existing,
            &new_reservation("leaf", "/h/v/workload/nested", 10),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            AdmissionDomainsError::AccountingOverlap { .. }
        ));
        assert_eq!(
            err.placement_diagnostic(),
            Some(PlacementDiagnostic::AccountingOverlap)
        );
        assert_eq!(
            PlacementDiagnostic::AccountingOverlap
                .rpc_error_code()
                .code(),
            -32016
        );
        // Existing ancestor/descendant pair, no new reservation involved.
        let pair = vec![
            reservation("a", "leaf", "/h/v", 10, 0),
            reservation("b", "leaf", "/h/v/workload", 10, 0),
        ];
        assert!(matches!(
            admission_domains(&domains, &pair, &new_reservation("leaf", "/elsewhere", 10))
                .unwrap_err(),
            AdmissionDomainsError::AccountingOverlap { .. }
        ));
        // Equal nodes overlap.
        let equal = vec![reservation("a", "leaf", "/h/v/workload", 10, 0)];
        assert!(matches!(
            admission_domains(
                &domains,
                &equal,
                &new_reservation("leaf", "/h/v/workload", 10)
            )
            .unwrap_err(),
            AdmissionDomainsError::AccountingOverlap { .. }
        ));
        // String-prefix siblings are not ancestors (segment-wise check).
        let siblings = vec![reservation("a", "leaf", "/h/v/workload", 10, 0)];
        assert!(admission_domains(
            &domains,
            &siblings,
            &new_reservation("leaf", "/h/v/workload2", 10)
        )
        .is_ok());
    }

    #[test]
    fn admission_domains_validates_tree_shape() {
        let dup = vec![domain("host", None, 1, 0), domain("host", None, 1, 0)];
        assert!(matches!(
            admission_domains(&dup, &[], &new_reservation("host", "/a", 1)).unwrap_err(),
            AdmissionDomainsError::DuplicateDomain(_)
        ));
        let domains = tree();
        assert!(matches!(
            admission_domains(&domains, &[], &new_reservation("nope", "/a", 1)).unwrap_err(),
            AdmissionDomainsError::UnknownDomain(_)
        ));
        let reservations = vec![reservation("r", "nope", "/a", 1, 0)];
        assert!(matches!(
            admission_domains(&domains, &reservations, &new_reservation("leaf", "/b", 1))
                .unwrap_err(),
            AdmissionDomainsError::UnknownDomain(_)
        ));
        let cycle = vec![domain("a", Some("b"), 1, 0), domain("b", Some("a"), 1, 0)];
        assert!(matches!(
            admission_domains(&cycle, &[], &new_reservation("a", "/x", 1)).unwrap_err(),
            AdmissionDomainsError::DomainCycle(_)
        ));
        let orphan = vec![domain("a", Some("missing"), 1, 0)];
        assert!(matches!(
            admission_domains(&orphan, &[], &new_reservation("a", "/x", 1)).unwrap_err(),
            AdmissionDomainsError::UnknownDomain(_)
        ));
    }

    // ---- pressure (§2.11) ---------------------------------------------------

    fn readings(
        current: MetricValue<u64>,
        high: LimitReading,
        max: LimitReading,
    ) -> DomainMemoryReadings {
        DomainMemoryReadings {
            memory_current_bytes: current,
            memory_high: high,
            memory_max: max,
            events: MemoryEventDeltas {
                high: MetricValue::value(0),
                max: MetricValue::value(0),
                oom: MetricValue::value(0),
                oom_kill: MetricValue::value(0),
            },
            psi_some_avg10: MetricValue::value(0.0),
            psi_full_avg10: MetricValue::value(0.0),
        }
    }

    fn finite(bytes: u64) -> LimitReading {
        LimitReading::Finite(bytes)
    }

    #[test]
    fn pressure_normal_and_free_ratio_boundaries() {
        // Effective limit = min(high, max) = 1000 here.
        let base =
            |current: u64| readings(MetricValue::value(current), finite(2_000), finite(1_000));
        assert_eq!(pressure_level(&base(100)), PressureLevel::Normal);
        assert_eq!(pressure_level(&base(800)), PressureLevel::Normal); // free exactly 20%
        assert_eq!(pressure_level(&base(801)), PressureLevel::Elevated);
        assert_eq!(pressure_level(&base(850)), PressureLevel::Elevated);
        assert_eq!(pressure_level(&base(900)), PressureLevel::Elevated); // free exactly 10%
        assert_eq!(pressure_level(&base(901)), PressureLevel::High);
        assert_eq!(pressure_level(&base(950)), PressureLevel::High); // free exactly 5%
        assert_eq!(pressure_level(&base(951)), PressureLevel::Critical);
        assert_eq!(pressure_level(&base(1_500)), PressureLevel::Critical); // over limit
                                                                           // Zero limit is critical (checked before ratios would divide by it).
        let zero = readings(MetricValue::value(0), finite(0), LimitReading::Unlimited);
        assert_eq!(pressure_level(&zero), PressureLevel::Critical);
        // memory.high alone can be the effective (finite) limit.
        let high_only = readings(
            MetricValue::value(950),
            finite(1_000),
            LimitReading::Unlimited,
        );
        assert_eq!(pressure_level(&high_only), PressureLevel::High);
    }

    #[test]
    fn pressure_raises_on_events_and_psi() {
        let mut r = readings(
            MetricValue::value(100),
            finite(1_000),
            LimitReading::Unlimited,
        );
        r.events.high = MetricValue::value(1);
        assert_eq!(pressure_level(&r), PressureLevel::High);

        let mut r = readings(
            MetricValue::value(100),
            finite(1_000),
            LimitReading::Unlimited,
        );
        r.events.max = MetricValue::value(2);
        assert_eq!(pressure_level(&r), PressureLevel::Critical);

        let mut r = readings(
            MetricValue::value(100),
            finite(1_000),
            LimitReading::Unlimited,
        );
        r.psi_some_avg10 = MetricValue::value(10.0);
        assert_eq!(pressure_level(&r), PressureLevel::Elevated);

        let mut r = readings(
            MetricValue::value(100),
            finite(1_000),
            LimitReading::Unlimited,
        );
        r.psi_some_avg10 = MetricValue::value(9.9);
        r.psi_full_avg10 = MetricValue::value(4.9);
        assert_eq!(pressure_level(&r), PressureLevel::Normal);

        let mut r = readings(
            MetricValue::value(100),
            finite(1_000),
            LimitReading::Unlimited,
        );
        r.psi_full_avg10 = MetricValue::value(5.0);
        assert_eq!(pressure_level(&r), PressureLevel::High);

        // oom/oom_kill deltas classify cleanup (§2.11 OOM section), they do
        // not raise the pressure level by themselves.
        let mut r = readings(
            MetricValue::value(100),
            finite(1_000),
            LimitReading::Unlimited,
        );
        r.events.oom = MetricValue::value(3);
        r.events.oom_kill = MetricValue::value(1);
        assert_eq!(pressure_level(&r), PressureLevel::Normal);
    }

    #[test]
    fn pressure_unavailable_usage_or_limit_is_unknown_fail_closed() {
        // Usage unavailable wins over every other signal.
        let mut r = readings(
            MetricValue::unavailable("permission denied"),
            finite(1_000),
            LimitReading::Unlimited,
        );
        r.events.max = MetricValue::value(5);
        assert_eq!(pressure_level(&r), PressureLevel::Unknown);
        assert!(!PressureLevel::Unknown.allows_new_admission());
        assert_eq!(
            PlacementDiagnostic::DomainMetricsUnavailable.code(),
            "domain_metrics_unavailable"
        );

        // Either limit unavailable -> effective limit unknown.
        for (high, max) in [
            (
                LimitReading::Unavailable {
                    reason: "no file".into(),
                },
                finite(1_000),
            ),
            (
                finite(1_000),
                LimitReading::Unavailable {
                    reason: "no file".into(),
                },
            ),
            (
                LimitReading::Unavailable {
                    reason: "no file".into(),
                },
                LimitReading::Unlimited,
            ),
        ] {
            let r = readings(MetricValue::value(10), high, max);
            assert_eq!(pressure_level(&r), PressureLevel::Unknown);
        }

        // PSI unavailable alone never blocks judgement (§2.11).
        let mut r = readings(
            MetricValue::value(850),
            finite(1_000),
            LimitReading::Unlimited,
        );
        r.psi_some_avg10 = MetricValue::unavailable("psi disabled");
        r.psi_full_avg10 = MetricValue::unavailable("psi disabled");
        assert_eq!(pressure_level(&r), PressureLevel::Elevated);

        // Events unavailable contribute no signal.
        let mut r = readings(
            MetricValue::value(100),
            finite(1_000),
            LimitReading::Unlimited,
        );
        r.events = MemoryEventDeltas::default();
        assert_eq!(pressure_level(&r), PressureLevel::Normal);
    }

    #[test]
    fn pressure_unlimited_domain_judged_by_events_and_psi() {
        let base = || {
            readings(
                MetricValue::value(100),
                LimitReading::Unlimited,
                LimitReading::Unlimited,
            )
        };
        assert_eq!(pressure_level(&base()), PressureLevel::Normal);
        let mut r = base();
        r.psi_some_avg10 = MetricValue::value(25.0);
        assert_eq!(pressure_level(&r), PressureLevel::Elevated);
        let mut r = base();
        r.events.high = MetricValue::value(1);
        assert_eq!(pressure_level(&r), PressureLevel::High);
        let mut r = base();
        r.events.max = MetricValue::value(1);
        assert_eq!(pressure_level(&r), PressureLevel::Critical);
    }

    #[test]
    fn pressure_status_recovery_failure_and_critical_unresolved() {
        // High by free ratio (9% free), recovery attempted and failed.
        let high = readings(
            MetricValue::value(910),
            finite(1_000),
            LimitReading::Unlimited,
        );
        assert_eq!(pressure_level(&high), PressureLevel::High);

        let unresolved = pressure_status(
            &high,
            PressureContext {
                recovery_failed: true,
                termination_allowed: false,
            },
        );
        assert_eq!(unresolved.level, PressureLevel::Critical);
        assert!(unresolved.critical_unresolved);
        assert_eq!(unresolved.status_name(), "critical_unresolved");
        assert!(!unresolved.allows_new_admission());

        let allowed = pressure_status(
            &high,
            PressureContext {
                recovery_failed: true,
                termination_allowed: true,
            },
        );
        assert_eq!(allowed.level, PressureLevel::Critical);
        assert!(!allowed.critical_unresolved);
        assert_eq!(allowed.status_name(), "critical");

        // Critical from readings alone, recovery not yet failed: not unresolved.
        let critical = readings(
            MetricValue::value(990),
            finite(1_000),
            LimitReading::Unlimited,
        );
        let status = pressure_status(&critical, PressureContext::default());
        assert_eq!(status.level, PressureLevel::Critical);
        assert!(!status.critical_unresolved);

        // Recovery failure only promotes High; Normal stays Normal.
        let normal = readings(
            MetricValue::value(100),
            finite(1_000),
            LimitReading::Unlimited,
        );
        let status = pressure_status(
            &normal,
            PressureContext {
                recovery_failed: true,
                termination_allowed: false,
            },
        );
        assert_eq!(status.level, PressureLevel::Normal);
        assert!(status.allows_new_admission());

        // Unknown propagates and refuses admission.
        let unknown = readings(
            MetricValue::unavailable("gone"),
            finite(1_000),
            LimitReading::Unlimited,
        );
        let status = pressure_status(&unknown, PressureContext::default());
        assert_eq!(status.level, PressureLevel::Unknown);
        assert!(!status.allows_new_admission());
    }
}
