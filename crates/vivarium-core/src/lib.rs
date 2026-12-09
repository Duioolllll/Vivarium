//! Vivarium core: pure scheduling logic and the shared contract between crates.
//!
//! No I/O lives here. Everything that touches the host goes through [`Platform`],
//! which `vivarium-sys` implements for Linux/WSL2 and tests implement with fakes.
//!
//! Ownership of modules (v0.1 parallel work):
//! - this file (shared types, `Platform`): changes need agreement across workers
//! - `config`, `admission`, `queue`, `pressure`, `eviction`, `gate`, `history`: scheduler worker

pub mod admission;
pub mod config;
pub mod eviction;
pub mod gate;
pub mod history;
pub mod pressure;
pub mod queue;
pub mod runtime_model;
pub mod state;
pub mod telemetry;

use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::PathBuf;

pub const MIB: u64 = 1024 * 1024;

/// Short stable agent id, e.g. "a3f2". Shown to users; never a PID or tmux session name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AgentId(pub String);

impl fmt::Display for AgentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    Interactive,
    Background,
}

/// Agent lifecycle states (design doc, "agent state detection and observability").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AgentState {
    Queued,
    Starting,
    Running,
    Gated,
    WaitingInput,
    Idle,
    Throttled,
    Evicted,
    Error,
    Done,
}

/// A metric that may be missing on this platform. Never report a missing value as 0.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Metric<T> {
    Value(T),
    Unavailable,
}

/// Pressure Stall Information line (`some` or `full`).
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct PsiLine {
    pub avg10: f64,
    pub avg60: f64,
    pub avg300: f64,
    pub total_us: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Psi {
    pub some: PsiLine,
    /// `None` for cpu PSI on kernels that do not report `full`.
    pub full: Option<PsiLine>,
}

/// Host-wide memory snapshot from /proc/meminfo (bytes).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct HostMemory {
    pub total: u64,
    /// Linux `MemAvailable`, before applying any admission cgroup bound.
    pub available: u64,
    pub swap_total: u64,
    pub swap_free: u64,
}

/// Per-agent cgroup usage sample.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CgroupUsage {
    /// `U_i` in the admission formula (memory.current).
    pub memory_current: u64,
    pub memory_peak: Metric<u64>,
    pub swap_current: Metric<u64>,
    pub cpu_usage_usec: Metric<u64>,
    pub pids: Metric<u64>,
    pub oom_kill: Metric<u64>,
    pub memory_pressure: Metric<Psi>,
}

/// What the host can enforce, as found by `vivarium doctor` (S3 platform check).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Capabilities {
    pub cgroup2: bool,
    pub delegated_memory: bool,
    pub delegated_pids: bool,
    pub delegated_cpu: bool,
    /// Not delegated on WSL2 (S3, 2026-12-07): disk I/O response falls back to gate tokens.
    pub delegated_io: bool,
    pub memory_reclaim: bool,
    pub cgroup_kill: bool,
    pub cgroup_freeze: bool,
    pub psi: bool,
    pub swap: bool,
}

/// Limits applied to one agent cgroup.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Limits {
    pub memory_high: Option<u64>,
    /// Hard cap, defaulting to `R_i * hard_limit_factor`.
    pub memory_max: Option<u64>,
    pub memory_swap_max: Option<u64>,
    pub pids_max: Option<u64>,
    pub cpu_weight: Option<u32>,
    /// (quota_usec, period_usec)
    pub cpu_max: Option<(u64, u64)>,
}

/// Cumulative memory events and the effective hard limit of one agent scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryEvents {
    pub max: u64,
    pub oom: u64,
    pub oom_kill: u64,
    #[serde(default)]
    pub oom_group_kill: u64,
    pub memory_max: Option<u64>,
}

/// Read-back of the controls used by the pressure policy.
pub struct PressureControls {
    pub page_size: u64,
    pub memory_high: Metric<Option<u64>>,
    pub cpu_weight: Metric<u32>,
    pub cpu_max: Metric<Option<(u64, u64)>>,
    pub io_weight: Metric<u32>,
    /// Requested and effective freezer state, respectively.
    pub children_frozen: Metric<(bool, bool)>,
}

/// Scheduler event, written as one JSONL line by `vivarium events --follow`.
///
/// `{"ts":"2026-12-07T10:52:03+09:00","agent":"a3f2","type":"state","from":"Running",
///   "to":"Evicted","reason":"memory_psi_full","mem_mb":2140,"snapshot":"cp-1"}`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub ts: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentId>,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<AgentState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<AgentState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mem_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub errno: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admission_memory: Option<admission::AvailableMemory>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admission_total: Option<admission::TotalMemory>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admission_fallback_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum PlatformError {
    #[error("unavailable on this platform: {0}")]
    Unavailable(String),
    #[error("ownership check failed for {agent}: {reason}")]
    NotOwned { agent: AgentId, reason: String },
    #[error("io error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{write}; limit rollback failed: {rollback}")]
    LimitRollback {
        #[source]
        write: Box<PlatformError>,
        rollback: Box<PlatformError>,
    },
    #[error("{0}")]
    Other(String),
}

/// Host operations the daemon needs. Implemented by `vivarium-sys` (Linux/WSL2).
///
/// Every mutating call must first pass the triple ownership match (SQLite record,
/// tmux metadata, /proc). Anything that fails it is measured only, never controlled.
pub trait Platform: Send + Sync {
    fn capabilities(&self) -> Capabilities;
    fn host_memory(&self) -> Result<HostMemory, PlatformError>;
    /// Platform-neutral admission domains (PLATFORM_BACKEND §3).
    /// The default derives them from the legacy cgroup-shaped list so
    /// existing implementations keep working unchanged.
    fn admission_domains(
        &self,
    ) -> Result<Vec<admission::AdmissionDomainSnapshot>, PlatformError> {
        Ok(self
            .admission_cgroup_limits()?
            .iter()
            .map(admission::AdmissionDomainSnapshot::from_cgroup_limit)
            .collect())
    }
    /// Legacy cgroup-shaped admission limits. Implementations that
    /// provide [`Platform::admission_domains`] should re-implement this
    /// by converting those snapshots (finite, measured domains only);
    /// the default stays empty for implementations that only override
    /// the legacy list above.
    fn admission_cgroup_limits(&self) -> Result<Vec<admission::CgroupMemoryLimit>, PlatformError> {
        Ok(Vec::new())
    }
    fn cpu_cores(&self) -> usize {
        std::thread::available_parallelism().map_or(1, |cores| cores.get())
    }
    /// Best-effort read of just the recorded agent scope, including after exit.
    fn memory_events(&self, _record: &OwnershipRecord) -> Option<MemoryEvents> {
        None
    }
    fn exited_normally(&self, _record: &OwnershipRecord) -> Option<bool> {
        None
    }
    /// True when the pane was registered but its workload was never released:
    /// no STARTED receipt and either no GO marker or an explicit spawn failure.
    /// Such an agent has no workload to recover as Running.
    fn never_started(&self, _record: &OwnershipRecord) -> bool {
        false
    }
    fn host_psi(&self, resource: PsiResource) -> Result<Metric<Psi>, PlatformError>;

    fn create_agent_scope(&self, agent: &AgentId, limits: &Limits) -> Result<(), PlatformError>;
    fn usage(&self, agent: &AgentId) -> Result<CgroupUsage, PlatformError>;
    fn pressure_controls(&self, agent: &AgentId) -> Result<PressureControls, PlatformError>;
    fn set_limits(&self, expected: &OwnershipRecord, limits: &Limits) -> Result<(), PlatformError>;
    /// memory.reclaim; returns bytes actually freed. Callers only use it when swap has room.
    fn reclaim(&self, expected: &OwnershipRecord, bytes: u64) -> Result<u64, PlatformError>;
    /// CPU pressure only, and only on child processes unless the agent is Idle/WaitingInput.
    fn freeze_children(
        &self,
        expected: &OwnershipRecord,
        frozen: bool,
    ) -> Result<(), PlatformError>;
    /// graceful -> grace -> SIGTERM -> recheck -> cgroup.kill -> recheck.
    /// Returns the number of descendants left (must be 0).
    fn terminate(
        &self,
        expected: &OwnershipRecord,
        grace: std::time::Duration,
    ) -> Result<usize, PlatformError> {
        self.terminate_if(expected, grace, None)?
            .ok_or_else(|| PlatformError::Other("unconditional termination declined".into()))
    }

    /// Check the optional authorization under the run lock, just before the
    /// first signal of this attempt. Returns None when authorization is declined.
    fn terminate_if(
        &self,
        expected: &OwnershipRecord,
        grace: std::time::Duration,
        authorize: Option<&mut dyn FnMut() -> Result<bool, PlatformError>>,
    ) -> Result<Option<usize>, PlatformError>;
}

/// The daemon's SQLite record for one agent: leg (a) of the triple ownership match.
/// Legs (b) tmux metadata and (c) /proc are checked against it by `vivarium-sys`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnershipRecord {
    pub agent: AgentId,
    /// Random per-agent secret stored in the tmux session environment.
    pub owner_token: String,
    pub tmux_socket: String,
    pub tmux_session: String,
    /// Pane (agent main process) PID and its /proc/<pid>/stat start time (field 22, clock ticks).
    pub root_pid: u32,
    pub root_start_ticks: u64,
    /// cgroup v2 path relative to /sys/fs/cgroup.
    pub cgroup: String,
    pub worktree: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PsiResource {
    Memory,
    Cpu,
    Io,
}
