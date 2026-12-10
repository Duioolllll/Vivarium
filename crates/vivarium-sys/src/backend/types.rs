//! Neutral DTOs and trait definitions (the §3 contract surface).

use std::path::PathBuf;

use vivarium_core::admission::MemoryControl;
use vivarium_core::runtime_model::{CapabilityStatus, PlatformCapabilities};
use vivarium_core::{AgentId, Capabilities, HostMemory, MemoryEvents, Metric, PlatformError, Psi};

/// Opaque resource-domain identity. On Linux this is the cgroup path
/// relative to the cgroup2 mount, with a leading `/`
/// (e.g. `/user.slice/vivarium.slice/agent-a3f2.scope/...`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DomainId(pub String);

impl DomainId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Opaque domain token. On Linux, the cgroup inode as a decimal string.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DomainToken(pub String);

/// A backend's capability report: the v0.1 core flags (kept byte-exact
/// for the `Platform` adapter) plus the frozen §2.13 capability report.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BackendCapabilities {
    pub core: Capabilities,
    pub platform: PlatformCapabilities,
}

impl BackendCapabilities {
    pub fn supported(&self, capability: vivarium_core::runtime_model::PlatformCapability) -> bool {
        self.platform
            .get(capability)
            .is_some_and(CapabilityStatus::is_supported)
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct DomainLimits {
    pub memory_high_bytes: Option<u64>,
    pub memory_max_bytes: Option<u64>,
    pub memory_swap_max_bytes: Option<u64>,
    pub cpu_max: Option<(u64, u64)>, // (quota_usec, period_usec)
    pub cpu_weight: Option<u32>,
    pub pids_max: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EffectiveLimits {
    pub requested: DomainLimits,
    pub effective: DomainLimits, // min(requested, ancestor bounds) — ARCH §2.2
    pub bound_by: Option<DomainId>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateDomainRequest {
    pub parent: Option<DomainId>,
    pub name: String,
    pub limits: DomainLimits,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DomainUsage {
    pub memory_current_bytes: Metric<u64>,
    pub cpu_usec: Metric<u64>,
    pub pids_current: Metric<u64>,
    pub populated: Metric<bool>,
    pub memory_events: Option<MemoryEvents>, // core type reused
}

/// Platform-neutral admission snapshot of one domain (§3).
/// `limit_bytes: None` = unbounded (host domain).
#[derive(Debug, Clone, PartialEq)]
pub struct AdmissionDomainSnapshot {
    pub domain: DomainId,
    pub control: MemoryControl,
    pub limit_bytes: Option<u64>,
    pub current_bytes: Metric<u64>,
    pub a_bytes: Metric<i128>,
}

impl From<&vivarium_core::admission::AdmissionDomainSnapshot> for AdmissionDomainSnapshot {
    fn from(snapshot: &vivarium_core::admission::AdmissionDomainSnapshot) -> Self {
        Self {
            domain: DomainId(snapshot.domain.clone()),
            control: snapshot.control,
            limit_bytes: snapshot.limit_bytes,
            current_bytes: snapshot.current_bytes,
            a_bytes: snapshot.a_bytes,
        }
    }
}

impl From<&AdmissionDomainSnapshot> for vivarium_core::admission::AdmissionDomainSnapshot {
    fn from(snapshot: &AdmissionDomainSnapshot) -> Self {
        Self {
            domain: snapshot.domain.as_str().to_owned(),
            control: snapshot.control,
            limit_bytes: snapshot.limit_bytes,
            current_bytes: snapshot.current_bytes,
            a_bytes: snapshot.a_bytes,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PressureKind {
    Memory,
    Cpu,
    Io,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KillOutcome {
    pub descendants_left: usize,
}

/// One domain's §2.11 pressure inputs. Every field is explicit:
/// unreadable items are `Metric::Unavailable(reason-carrying)`, never
/// substituted with 0 (T-2). `effective_limit_bytes` is the minimum of
/// the finite `memory.max`/`memory.high`; `u64::MAX` means both read
/// back as unlimited (`max`).
#[derive(Debug, Clone, PartialEq)]
pub struct DomainPressureSample {
    pub domain: DomainId,
    pub memory_current_bytes: Metric<u64>,
    pub effective_limit_bytes: Metric<u64>,
    pub events_high: Metric<u64>,
    pub events_max: Metric<u64>,
    pub events_oom: Metric<u64>,
    pub events_oom_kill: Metric<u64>,
    pub psi_memory: Metric<Psi>,
}

pub trait ResourceDomainBackend: Send + Sync + 'static {
    fn capabilities(&self) -> BackendCapabilities;
    fn create_domain(&self, req: &CreateDomainRequest) -> Result<DomainId, PlatformError>;
    fn apply_limits(
        &self,
        domain: &DomainId,
        limits: &DomainLimits,
    ) -> Result<EffectiveLimits, PlatformError>;
    fn usage(&self, domain: &DomainId) -> Result<DomainUsage, PlatformError>;
    /// Admission snapshots. An empty `domains` slice means "all
    /// admission domains the backend derives itself" (host + finite
    /// ancestors on Linux); a non-empty slice scopes the Linux result
    /// to those domains as well (the Linux hierarchy walk is the
    /// source of truth either way).
    fn admission_snapshot(
        &self,
        domains: &[DomainId],
    ) -> Result<Vec<AdmissionDomainSnapshot>, PlatformError>;
    fn host_memory(&self) -> Result<HostMemory, PlatformError>;
    fn pressure(&self, kind: PressureKind) -> Result<Metric<Psi>, PlatformError>;
    fn pressure_sample(&self, domain: &DomainId) -> Result<DomainPressureSample, PlatformError>;
    fn reclaim(&self, domain: &DomainId, bytes: u64) -> Result<Metric<u64>, PlatformError>;
    fn freeze(&self, domain: &DomainId, frozen: bool) -> Result<(), PlatformError>;
    fn kill_tree(&self, domain: &DomainId) -> Result<KillOutcome, PlatformError>;
    fn is_populated(&self, domain: &DomainId) -> Result<Metric<bool>, PlatformError>;
    /// Remove an empty domain the backend owns; refuse otherwise.
    fn remove_domain(&self, domain: &DomainId) -> Result<(), PlatformError>;
    fn manager_domain(&self) -> Result<Option<DomainId>, PlatformError>;
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub boot_id: String,
    pub start_token: String, // opaque serialized start time
    pub uid: Option<u32>,
    pub exe: Option<PathBuf>,
    pub domain_rel: Option<String>, // opaque (Linux: cgroup rel. path)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessSignal {
    Int,
    Term,
    Kill,
    Stop,
    Cont,
}

pub trait ProcessCatalog: Send + Sync + 'static {
    fn boot_id(&self) -> Result<String, PlatformError>;
    fn identity(&self, pid: u32) -> Result<Option<ProcessIdentity>, PlatformError>;
    fn is_same_process(&self, id: &ProcessIdentity) -> Result<bool, PlatformError>;
    fn descendants(&self, root_pid: u32) -> Result<Vec<ProcessIdentity>, PlatformError>;
    fn domain_pids(&self, domain: &DomainId) -> Result<Vec<u32>, PlatformError>;
    fn signal_process(&self, id: &ProcessIdentity, sig: ProcessSignal)
        -> Result<(), PlatformError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlacementKind {
    Standalone,
    Nested,
    Adopt,
}

#[derive(Debug, Clone)]
pub struct PlacementContext {
    pub pid: u32,
    pub requested: Option<PlacementKind>,
    /// Harness capability (§2.9/§2.1 step 2): the harness tracks the
    /// provider PID, so the launch must be InPlaceExec.
    pub tracks_pid: bool,
    /// From the trusted global config key
    /// `placement.allow_parent_limit_escape` (D61, default `false`).
    pub allow_parent_limit_escape: bool,
    /// From the trusted global config key
    /// `placement.delegated_roots` (D63, default empty): absolute
    /// cgroup paths recognized as delegated outside systemd.
    pub delegated_roots: Vec<PathBuf>,
    /// D77 termination consent carried from the harness capabilities:
    /// the harness accepts Vivarium killing a Nested workload.
    pub accepts_vivarium_kill: bool,
    /// D77: the harness accepts scope termination of a Nested workload.
    pub accepts_scope_termination: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlacementPlan {
    pub kind: PlacementKind,
    pub host_domain: Option<DomainId>,
    pub control_boundary: Option<DomainId>,
    pub admission_domains: Vec<DomainId>,
    pub accounting_domain: Option<DomainId>,
    pub host_oom_policy: Option<String>,
    /// §2.12/D80 probe fingerprint (frozen core type). `prepare` and
    /// runtime re-verification diff against it; `None` for backends that
    /// do not probe a real cgroup environment (the fake).
    pub fingerprint: Option<vivarium_core::runtime_model::PlacementFingerprint>,
    /// §2.1 step 2: the harness tracks PIDs, so launch is InPlaceExec.
    pub forced_in_place_exec: bool,
    /// D77 consent stamped from the probe context (never trusted from
    /// a caller-supplied plan alone: `prepare` re-checks it, and the
    /// fingerprint re-verification re-probes with these inputs).
    pub accepts_vivarium_kill: bool,
    pub accepts_scope_termination: bool,
    /// Probe inputs stamped by the prober so `prepare` can re-probe
    /// and diff the §2.12 fingerprint instead of trusting this plan.
    pub probe_pid: u32,
    pub probe_requested: Option<PlacementKind>,
    pub probe_tracks_pid: bool,
    pub probe_allow_parent_limit_escape: bool,
    pub probe_delegated_roots: Vec<PathBuf>,
}

impl PlacementPlan {
    /// D77: with OOMPolicy=stop a kernel OOM of the workload leaf stops
    /// the whole harness scope; Nested defaults then use memory.high.
    pub fn oom_policy_stop_risk(&self) -> bool {
        self.host_oom_policy.as_deref() == Some("stop")
    }
}

/// D69 diagnostic code, e.g. `not_delegated`, `parent_limit_escape`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub code: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PreparedPlacement {
    pub domain: DomainId,
    pub control_boundary: DomainId,
}

pub trait PlacementProber: Send + Sync + 'static {
    fn probe(&self, ctx: &PlacementContext) -> Result<PlacementPlan, Vec<Diagnostic>>;
    fn prepare(
        &self,
        plan: &PlacementPlan,
        limits: &DomainLimits,
    ) -> Result<PreparedPlacement, Vec<Diagnostic>>;
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TerminalSessionId(pub String);

#[derive(Debug, Clone, PartialEq)]
pub struct CreateTerminalRequest {
    pub agent: AgentId,
    pub owner_nonce_hex: String,
    pub cwd: PathBuf,
    pub command: Vec<String>, // argv array; no shell strings (R-2)
    pub env: Vec<(String, String)>,
}

pub trait TerminalBackend: Send + Sync + 'static {
    fn create_session(
        &self,
        req: &CreateTerminalRequest,
    ) -> Result<TerminalSessionId, PlatformError>;
    fn capture(&self, session: &TerminalSessionId, lines: usize) -> Result<String, PlatformError>;
    fn session_identity(
        &self,
        session: &TerminalSessionId,
    ) -> Result<Option<ProcessIdentity>, PlatformError>;
    fn session_alive(&self, session: &TerminalSessionId) -> bool;
    fn destroy_session(&self, session: &TerminalSessionId) -> Result<(), PlatformError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchKind {
    Terminal,
    InPlaceExec,
    DaemonSpawn,
    None,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SpawnRequest {
    pub domain: DomainId,
    pub agent: AgentId,
    pub owner_nonce_hex: String,
    pub cwd: PathBuf,
    pub command: Vec<String>,
    pub env: Vec<(String, String)>,
    pub kind: LaunchKind,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LaunchedWorkload {
    pub identity: ProcessIdentity,
    pub domain: DomainId,
}

pub trait LaunchBackend: Send + Sync + 'static {
    fn spawn(&self, req: &SpawnRequest) -> Result<LaunchedWorkload, PlatformError>;
    /// Success never returns (the process image is replaced).
    fn exec_in_place(&self, req: &SpawnRequest) -> Result<(), PlatformError>;
    fn exited(&self, workload: &LaunchedWorkload) -> Result<bool, PlatformError>;
    fn exit_code(&self, workload: &LaunchedWorkload) -> Metric<i32>;
}

pub trait PlatformBackend: Send + Sync + 'static {
    fn resources(&self) -> &dyn ResourceDomainBackend;
    fn processes(&self) -> &dyn ProcessCatalog;
    fn placement(&self) -> &dyn PlacementProber;
    fn terminal(&self) -> &dyn TerminalBackend;
    fn launch(&self) -> &dyn LaunchBackend;
}
