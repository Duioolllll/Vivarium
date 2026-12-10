//! Platform backend boundary (D71, PLATFORM_BACKEND.md §3).
//!
//! Five OS-facing traits (`ResourceDomainBackend`, `ProcessCatalog`,
//! `PlacementProber`, `TerminalBackend`, `LaunchBackend`) plus the
//! neutral DTOs they exchange. The Linux implementation delegates to
//! the existing `cgroup`/`procfs`/`ownership`/`tmux`/`doctor` modules;
//! `LinuxPlatform` keeps its v0.1 inherent launch/control logic, which
//! the core `Platform` adapter (step 4) delegates to unchanged.
//!
//! Unavailable readings are `Metric::Unavailable`, never 0 and never
//! "unlimited" guessed from a missing file (§2.11).

pub mod adapter;

#[cfg(feature = "fake-backend")]
pub mod fake;

pub mod placement;

use std::path::PathBuf;

use vivarium_core::admission::MemoryControl;
use vivarium_core::runtime_model::{CapabilityStatus, PlatformCapabilities};
use vivarium_core::{AgentId, Capabilities, HostMemory, MemoryEvents, Metric, PlatformError, Psi};

use crate::platform::LinuxBackend;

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

// ---------------------------------------------------------------------------
// Linux implementation: trait-level delegation to the existing modules.
// The v0.1 agent/record control paths (launch_agent, terminate, ...)
// stay on LinuxPlatform itself and are reached by the core adapter.

use std::fs;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

use vivarium_core::{Limits, PsiResource};

use crate::procfs;
use crate::{cgroup, io_error, other, ownership, tmux, unavailable};

fn limits_to_core(limits: &DomainLimits) -> Limits {
    Limits {
        memory_high: limits.memory_high_bytes,
        memory_max: limits.memory_max_bytes,
        memory_swap_max: limits.memory_swap_max_bytes,
        pids_max: limits.pids_max,
        cpu_weight: limits.cpu_weight,
        cpu_max: limits.cpu_max,
    }
}

fn finite(text: &str) -> Option<u64> {
    match text.trim() {
        "max" => None,
        value => value.parse().ok(),
    }
}

fn read_core_limits(abs: &Path) -> Result<DomainLimits, PlatformError> {
    // Absent knob file (controller inactive) reads as unset; any other
    // read failure or unparseable content is an Err, never silently
    // merged into None (= unlimited) (item 4).
    fn read_knob(abs: &Path, name: &str) -> Result<Option<String>, PlatformError> {
        match fs::read_to_string(abs.join(name)) {
            Ok(text) => Ok(Some(text)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io_error(&abs.join(name), error)),
        }
    }
    fn finite_knob(abs: &Path, name: &str) -> Result<Option<u64>, PlatformError> {
        match read_knob(abs, name)? {
            None => Ok(None),
            Some(text) => match text.trim() {
                "max" => Ok(None),
                value => value
                    .parse()
                    .map(Some)
                    .map_err(|_| other(format!("{name} has invalid value {value:?}"))),
            },
        }
    }
    let cpu_max = match read_knob(abs, "cpu.max")? {
        None => None,
        Some(text) => {
            let mut parts = text.split_whitespace();
            let quota = parts.next().ok_or_else(|| other("cpu.max is empty"))?;
            let period: u64 = parts
                .next()
                .ok_or_else(|| other("cpu.max has no period"))?
                .parse()
                .map_err(|_| other("cpu.max period is invalid"))?;
            if quota == "max" {
                None
            } else {
                let quota: u64 = quota
                    .parse()
                    .map_err(|_| other("cpu.max quota is invalid"))?;
                Some((quota, period))
            }
        }
    };
    let cpu_weight = match read_knob(abs, "cpu.weight")? {
        None => None,
        Some(text) => Some(
            text.trim()
                .parse()
                .map_err(|_| other(format!("cpu.weight is invalid: {:?}", text.trim())))?,
        ),
    };
    Ok(DomainLimits {
        memory_high_bytes: finite_knob(abs, "memory.high")?,
        memory_max_bytes: finite_knob(abs, "memory.max")?,
        memory_swap_max_bytes: finite_knob(abs, "memory.swap.max")?,
        cpu_max,
        cpu_weight,
        pids_max: finite_knob(abs, "pids.max")?,
    })
}

fn domain_abs(domain: &DomainId) -> Result<PathBuf, PlatformError> {
    cgroup::absolute(domain.as_str())
        .ok_or_else(|| other(format!("invalid domain id {}", domain.as_str())))
}

// ---------------------------------------------------------------------------
// Dirfd-pinned domain operations (TOCTOU, D80; PM review deviation 9).
//
// Every trait-level Linux operation that writes or kills opens the domain
// with `cgroup::Dir::open_pinned` (stat + fd open + inode re-check, the
// same pinning the v0.1 record paths use) and performs the write through
// the pinned `/proc/self/fd/<dirfd>` path, after `verify_unchanged`
// refuses with `placement_changed:inode` when the directory at the domain
// path was replaced after the open. A replacement therefore can never
// redirect a write/kill to the new directory. Pure reads (usage,
// pressure_sample, is_populated, domain_pids) stay path-based: a stale
// read there cannot lead to a write or kill within the same operation.

fn pinned_domain(abs: &Path) -> Result<cgroup::Dir, PlatformError> {
    cgroup::Dir::open_pinned(abs)
}

fn is_placement_changed(err: &PlatformError) -> bool {
    err.to_string().contains("placement_changed:inode")
}

fn apply_limits_pinned(
    dir: &cgroup::Dir,
    abs: &Path,
    limits: &DomainLimits,
) -> Result<EffectiveLimits, PlatformError> {
    dir.verify_unchanged(abs)?;
    cgroup::apply_limits(&dir.path(), &limits_to_core(limits))?;
    Ok(EffectiveLimits {
        requested: limits.clone(),
        effective: read_core_limits(&dir.path())?,
        bound_by: None,
    })
}

fn reclaim_pinned(dir: &cgroup::Dir, abs: &Path, bytes: u64) -> Result<Metric<u64>, PlatformError> {
    dir.verify_unchanged(abs)?;
    // §2.11: unsupported/unpermitted reclaim is an explicit Unavailable
    // metric, distinct from a successful Value(0). An inode change above
    // is an Err instead: refusing to act on a replaced domain is not the
    // same signal as a kernel without reclaim support.
    Ok(match cgroup::reclaim(&dir.path(), bytes) {
        Ok(freed) => Metric::Value(freed),
        Err(_) => Metric::Unavailable,
    })
}

fn freeze_pinned(dir: &cgroup::Dir, abs: &Path, frozen: bool) -> Result<(), PlatformError> {
    dir.verify_unchanged(abs)?;
    cgroup::freeze(&dir.path(), frozen)
}

fn kill_tree_pinned(dir: &cgroup::Dir, abs: &Path) -> Result<KillOutcome, PlatformError> {
    dir.verify_unchanged(abs)?;
    cgroup::write(&dir.path().join("cgroup.kill"), "1", false)?;
    let descendants_left = cgroup::members(&dir.path()).map_or(0, |members| members.len());
    Ok(KillOutcome { descendants_left })
}

fn remove_domain_pinned(
    dir: &cgroup::Dir,
    abs: &Path,
    boundary: &Path,
) -> Result<(), PlatformError> {
    dir.verify_unchanged(abs)?;
    if !abs.starts_with(boundary) {
        return Err(unavailable(format!(
            "remove_domain refused: {} is outside control boundary {}",
            abs.display(),
            boundary.display()
        )));
    }
    if cgroup::populated(&dir.path()).unwrap_or(false) {
        return Err(other("domain is populated"));
    }
    // Remove through the pinned parent so a parent replacement cannot
    // redirect the rmdir either; re-check the child inode through the
    // pinned parent immediately before removing.
    let (parent, name) = (
        abs.parent().ok_or_else(|| other("invalid domain id"))?,
        abs.file_name().ok_or_else(|| other("invalid domain id"))?,
    );
    let parent = cgroup::Dir::open_pinned(parent)?;
    let child = parent.path().join(name);
    if cgroup::inode(&child)? != dir.inode() {
        return Err(other(format!(
            "placement_changed:inode: cgroup at {} was replaced",
            abs.display()
        )));
    }
    fs::remove_dir(&child).map_err(|e| io_error(&child, e))
}

/// The Linux backend's control boundary: the configured slice cgroup
/// under the user manager group (D93 slice + manager group). Trait
/// write/kill ops may only act at or below this path.
fn control_boundary_abs(backend: &LinuxBackend) -> Option<PathBuf> {
    backend
        .manager_group_path()
        .map(|group| group.join(backend.slice_name()))
}

fn ensure_within_boundary(backend: &LinuxBackend, abs: &Path) -> Result<(), PlatformError> {
    let boundary = control_boundary_abs(backend).ok_or_else(|| {
        unavailable("no control boundary (systemd user manager unavailable)")
    })?;
    if abs.starts_with(&boundary) {
        Ok(())
    } else {
        Err(unavailable(format!(
            "domain {} is outside control boundary {}",
            abs.display(),
            boundary.display()
        )))
    }
}

/// Roll back a partially created domain directory after a create
/// failure. A successful rollback returns the original error; a
/// failed rollback is reported combined with it instead of being
/// swallowed (an orphaned domain must be visible, never silent).
fn rollback_created_dir(path: &Path, err: PlatformError) -> PlatformError {
    match fs::remove_dir(path) {
        Ok(()) => err,
        Err(rollback) => other(format!(
            "{err}; rollback of {} failed: {rollback}",
            path.display()
        )),
    }
}

fn create_domain_at(
    parent_abs: &Path,
    name: &str,
    limits: &DomainLimits,
) -> Result<PathBuf, PlatformError> {
    let mut components = Path::new(name).components();
    if !matches!(components.next(), Some(std::path::Component::Normal(_)))
        || components.next().is_some()
    {
        return Err(other("invalid domain name"));
    }
    let parent = pinned_domain(parent_abs)?;
    let pinned_child = parent.path().join(name);
    fs::create_dir(&pinned_child).map_err(|e| io_error(&pinned_child, e))?;
    let child = match pinned_domain(&pinned_child) {
        Ok(child) => child,
        Err(err) => return Err(rollback_created_dir(&pinned_child, err)),
    };
    if let Err(err) = cgroup::apply_limits(&child.path(), &limits_to_core(limits)) {
        return Err(rollback_created_dir(&pinned_child, err));
    }
    Ok(parent_abs.join(name))
}

fn metric_read<T>(value: Option<T>) -> Metric<T> {
    procfs::metric(value)
}

fn pressure_sample_at(abs: &Path, domain: &DomainId) -> DomainPressureSample {
    let read = |name: &str| fs::read_to_string(abs.join(name)).ok();
    let number = |name: &str| read(name).and_then(|t| t.trim().parse().ok());
    let events = read("memory.events").unwrap_or_default();
    let event = |key: &str| procfs::metric(procfs::keyed_u64(&events, key));
    // Either limit file unreadable (or unparseable) makes the effective
    // limit Unavailable: the readable one alone must never masquerade as
    // the binding limit. Both present and "max" keeps the documented
    // Value(u64::MAX) unlimited sentinel.
    enum LimitRead {
        Unlimited,
        Finite(u64),
        Unavailable,
    }
    let limit_read = |text: &str| match text.trim() {
        "max" => LimitRead::Unlimited,
        value => match value.parse() {
            Ok(bytes) => LimitRead::Finite(bytes),
            Err(_) => LimitRead::Unavailable,
        },
    };
    let effective_limit = match (read("memory.max"), read("memory.high")) {
        (Some(max), Some(high)) => {
            match (limit_read(&max), limit_read(&high)) {
                (LimitRead::Unavailable, _) | (_, LimitRead::Unavailable) => {
                    Metric::Unavailable
                }
                (LimitRead::Unlimited, LimitRead::Unlimited) => Metric::Value(u64::MAX),
                (LimitRead::Finite(a), LimitRead::Unlimited) => Metric::Value(a),
                (LimitRead::Unlimited, LimitRead::Finite(b)) => Metric::Value(b),
                (LimitRead::Finite(a), LimitRead::Finite(b)) => Metric::Value(a.min(b)),
            }
        }
        _ => Metric::Unavailable,
    };
    DomainPressureSample {
        domain: domain.clone(),
        memory_current_bytes: metric_read(number("memory.current")),
        effective_limit_bytes: effective_limit,
        events_high: event("high"),
        events_max: event("max"),
        events_oom: event("oom"),
        events_oom_kill: event("oom_kill"),
        psi_memory: metric_read(
            read("memory.pressure")
                .and_then(|text| procfs::parse_psi(&text))
                .filter(|psi| psi.full.is_some()),
        ),
    }
}

fn identity_of(pid: u32) -> Result<Option<ProcessIdentity>, PlatformError> {
    let Some(evidence) = procfs::evidence(pid)? else {
        return Ok(None);
    };
    let uid = fs::read_to_string(Path::new("/proc").join(pid.to_string()).join("status"))
        .ok()
        .and_then(|status| {
            status.lines().find_map(|line| {
                let rest = line.strip_prefix("Uid:")?;
                rest.split_whitespace().next()?.parse().ok()
            })
        });
    Ok(Some(ProcessIdentity {
        pid,
        boot_id: ownership::boot_id().unwrap_or_default(),
        start_token: evidence.process.start_ticks.to_string(),
        uid,
        exe: fs::read_link(Path::new("/proc").join(pid.to_string()).join("exe")).ok(),
        domain_rel: evidence.cgroup,
    }))
}

fn signal_of(sig: ProcessSignal) -> i32 {
    match sig {
        ProcessSignal::Int => libc::SIGINT,
        ProcessSignal::Term => libc::SIGTERM,
        ProcessSignal::Kill => libc::SIGKILL,
        ProcessSignal::Stop => libc::SIGSTOP,
        ProcessSignal::Cont => libc::SIGCONT,
    }
}

impl ResourceDomainBackend for LinuxBackend {
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            core: self.core_capabilities(),
            platform: self.platform_capabilities(),
        }
    }

    fn create_domain(&self, req: &CreateDomainRequest) -> Result<DomainId, PlatformError> {
        let parent = match &req.parent {
            Some(parent) => domain_abs(parent)?,
            None => PathBuf::from(cgroup::MOUNT),
        };
        ensure_within_boundary(self, &parent)?;
        let path = create_domain_at(&parent, &req.name, &req.limits)?;
        Ok(DomainId(cgroup::relative(&path)?))
    }

    fn apply_limits(
        &self,
        domain: &DomainId,
        limits: &DomainLimits,
    ) -> Result<EffectiveLimits, PlatformError> {
        let abs = domain_abs(domain)?;
        ensure_within_boundary(self, &abs)?;
        let dir = pinned_domain(&abs)?;
        apply_limits_pinned(&dir, &abs, limits)
    }

    fn usage(&self, domain: &DomainId) -> Result<DomainUsage, PlatformError> {
        let abs = domain_abs(domain)?;
        let usage = cgroup::usage(&abs)?;
        let events = (|| {
            let text = fs::read_to_string(abs.join("memory.events")).ok()?;
            let max_text = fs::read_to_string(abs.join("memory.max")).ok()?;
            Some(MemoryEvents {
                max: procfs::keyed_u64(&text, "max")?,
                oom: procfs::keyed_u64(&text, "oom")?,
                oom_kill: procfs::keyed_u64(&text, "oom_kill")?,
                oom_group_kill: procfs::keyed_u64(&text, "oom_group_kill").unwrap_or(0),
                memory_max: finite(&max_text),
            })
        })();
        Ok(DomainUsage {
            memory_current_bytes: Metric::Value(usage.memory_current),
            cpu_usec: usage.cpu_usage_usec,
            pids_current: usage.pids,
            populated: metric_read(cgroup::populated(&abs).ok()),
            memory_events: events,
        })
    }

    fn admission_snapshot(
        &self,
        domains: &[DomainId],
    ) -> Result<Vec<AdmissionDomainSnapshot>, PlatformError> {
        // Honour the requested scope (trait contract): a non-empty list
        // returns only those domains (the synthetic host snapshot only
        // when "/" was requested); empty keeps the legacy full walk.
        let scoped = |domain: &DomainId| {
            domains.is_empty() || domains.iter().any(|d| d == domain)
        };
        let mut snapshots: Vec<AdmissionDomainSnapshot> = cgroup::admission_memory_limits(
            self.manager_group_path().as_deref(),
            self.slice_name(),
        )?
        .iter()
        .map(|limit| {
            AdmissionDomainSnapshot::from(
                &vivarium_core::admission::AdmissionDomainSnapshot::from_cgroup_limit(limit),
            )
        })
        .filter(|snapshot| scoped(&snapshot.domain))
        .collect();
        if scoped(&DomainId("/".to_owned())) {
            let host = procfs::host_memory()?;
            snapshots.push(AdmissionDomainSnapshot {
                domain: DomainId("/".to_owned()),
                control: MemoryControl::Max,
                limit_bytes: None,
                current_bytes: Metric::Value(host.total.saturating_sub(host.available)),
                a_bytes: Metric::Value(i128::from(host.available)),
            });
        }
        Ok(snapshots)
    }

    fn host_memory(&self) -> Result<HostMemory, PlatformError> {
        procfs::host_memory()
    }

    fn pressure(&self, kind: PressureKind) -> Result<Metric<Psi>, PlatformError> {
        let resource = match kind {
            PressureKind::Memory => PsiResource::Memory,
            PressureKind::Cpu => PsiResource::Cpu,
            PressureKind::Io => PsiResource::Io,
        };
        Ok(procfs::host_psi(resource))
    }

    fn pressure_sample(&self, domain: &DomainId) -> Result<DomainPressureSample, PlatformError> {
        Ok(pressure_sample_at(&domain_abs(domain)?, domain))
    }

    fn reclaim(&self, domain: &DomainId, bytes: u64) -> Result<Metric<u64>, PlatformError> {
        let abs = domain_abs(domain)?;
        ensure_within_boundary(self, &abs)?;
        let dir = match pinned_domain(&abs) {
            Ok(dir) => dir,
            Err(err) if is_placement_changed(&err) => return Err(err),
            Err(_) => return Ok(Metric::Unavailable),
        };
        reclaim_pinned(&dir, &abs, bytes)
    }

    fn freeze(&self, domain: &DomainId, frozen: bool) -> Result<(), PlatformError> {
        let abs = domain_abs(domain)?;
        ensure_within_boundary(self, &abs)?;
        let dir = pinned_domain(&abs)?;
        freeze_pinned(&dir, &abs, frozen)
    }

    fn kill_tree(&self, domain: &DomainId) -> Result<KillOutcome, PlatformError> {
        let abs = domain_abs(domain)?;
        ensure_within_boundary(self, &abs)?;
        let dir = pinned_domain(&abs)?;
        kill_tree_pinned(&dir, &abs)
    }

    fn is_populated(&self, domain: &DomainId) -> Result<Metric<bool>, PlatformError> {
        Ok(metric_read(cgroup::populated(&domain_abs(domain)?).ok()))
    }

    fn remove_domain(&self, domain: &DomainId) -> Result<(), PlatformError> {
        let abs = domain_abs(domain)?;
        let boundary = control_boundary_abs(self).ok_or_else(|| {
            unavailable("no control boundary (systemd user manager unavailable)")
        })?;
        let dir = pinned_domain(&abs)?;
        remove_domain_pinned(&dir, &abs, &boundary)
    }

    fn manager_domain(&self) -> Result<Option<DomainId>, PlatformError> {
        Ok(self
            .manager_group_path()
            .and_then(|path| cgroup::relative(&path).ok())
            .map(DomainId))
    }
}

impl ProcessCatalog for LinuxBackend {
    fn boot_id(&self) -> Result<String, PlatformError> {
        ownership::boot_id()
    }

    fn identity(&self, pid: u32) -> Result<Option<ProcessIdentity>, PlatformError> {
        identity_of(pid)
    }

    fn is_same_process(&self, id: &ProcessIdentity) -> Result<bool, PlatformError> {
        Ok(match identity_of(id.pid)? {
            Some(current) => {
                current.start_token == id.start_token
                    && current.boot_id == id.boot_id
                    && id.uid.map_or(true, |uid| current.uid == Some(uid))
            }
            None => false,
        })
    }

    fn descendants(&self, root_pid: u32) -> Result<Vec<ProcessIdentity>, PlatformError> {
        let mut identities = Vec::new();
        for process in procfs::tree(root_pid)? {
            if process.live() {
                if let Ok(Some(identity)) = identity_of(process.pid) {
                    identities.push(identity);
                }
            }
        }
        Ok(identities)
    }

    fn domain_pids(&self, domain: &DomainId) -> Result<Vec<u32>, PlatformError> {
        Ok(cgroup::members(&domain_abs(domain)?)?.into_iter().collect())
    }

    fn signal_process(
        &self,
        id: &ProcessIdentity,
        sig: ProcessSignal,
    ) -> Result<(), PlatformError> {
        if !self.is_same_process(id)? {
            return Err(other(format!(
                "process {} identity mismatch; not signalling",
                id.pid
            )));
        }
        // B7: signal through a pidfd pinned to the verified process
        // (no check-then-kill race on a reused pid number).
        let evidence = procfs::evidence(id.pid)
            .map_err(|e| other(format!("cannot verify process {}: {e}", id.pid)))?
            .ok_or_else(|| {
                other(format!(
                    "process {} identity mismatch; not signalling",
                    id.pid
                ))
            })?;
        crate::ownership::signal(&evidence, signal_of(sig))
    }
}

impl PlacementProber for LinuxBackend {
    fn probe(&self, ctx: &PlacementContext) -> Result<PlacementPlan, Vec<Diagnostic>> {
        // SP-5 port (§2.1 selection + §2.6 checks + §2.12 fingerprint),
        // read-only. Both policy inputs come from the caller-loaded
        // trusted global config (`placement.allow_parent_limit_escape`,
        // `placement.delegated_roots`; D61/D63) via the context.
        let mut plan = placement::probe_with_source(
            &placement::ProbeSource::real(),
            ctx.pid,
            ctx.requested,
            ctx.tracks_pid,
            ctx.allow_parent_limit_escape,
            &ctx.delegated_roots,
        )?;
        plan.accepts_vivarium_kill = ctx.accepts_vivarium_kill;
        plan.accepts_scope_termination = ctx.accepts_scope_termination;
        plan.probe_pid = ctx.pid;
        plan.probe_requested = ctx.requested;
        plan.probe_tracks_pid = ctx.tracks_pid;
        plan.probe_allow_parent_limit_escape = ctx.allow_parent_limit_escape;
        plan.probe_delegated_roots = ctx.delegated_roots.clone();
        Ok(plan)
    }

    fn prepare(
        &self,
        plan: &PlacementPlan,
        limits: &DomainLimits,
    ) -> Result<PreparedPlacement, Vec<Diagnostic>> {
        let diag = |code: &str| {
            vec![Diagnostic {
                code: code.to_owned(),
            }]
        };
        // §2.11/D77: a Nested leaf may carry memory.max only with the
        // harness's full termination consent, whatever its OOMPolicy
        // (the previous stop-risk-only gate let OOMPolicy=continue or
        // unset slip through without consent).
        if plan.kind == PlacementKind::Nested && limits.memory_max_bytes.is_some() {
            let caps = vivarium_core::runtime_model::HarnessCapabilities {
                accepts_vivarium_kill: plan.accepts_vivarium_kill,
                accepts_scope_termination: plan.accepts_scope_termination,
                ..vivarium_core::runtime_model::HarnessCapabilities::default()
            };
            if let Err(diagnostic) = caps.check_nested_memory_max() {
                let code = diagnostic.code().to_owned();
                return Err(diag(&code));
            }
        }
        // Adopt is observe-only (§2.1): prepare must never write
        // limits onto an already-running adopted workload's domain.
        if plan.kind == PlacementKind::Adopt {
            return Err(diag("adopt_prepare_refused"));
        }
        if plan.kind == PlacementKind::Nested {
            // Nested prepare (creating `<host>/vivarium/workload` inside
            // a harness cgroup) is a later daemon-wiring task; this
            // stage ships the read-only probe only, so no product code
            // writes to a real cgroup here yet.
            return Err(diag("nested_prepare_not_implemented"));
        }
        // §2.12/D80: re-probe and diff the fingerprint before writing
        // anything; a changed ancestor limit (or chain) since probe
        // time refuses placement_changed:<field> instead of silently
        // applying limits under a stale plan.
        if let Some(fingerprint) = &plan.fingerprint {
            let now = placement::fingerprint_now(
                &placement::ProbeSource::real(),
                plan.probe_pid,
                &plan.probe_delegated_roots,
                plan.probe_allow_parent_limit_escape,
            )?;
            if let Some(field) = fingerprint.diff(&now).first() {
                return Err(diag(&format!("placement_changed:{}", field.as_str())));
            }
        }
        let domain = plan
            .accounting_domain
            .clone()
            .or_else(|| plan.control_boundary.clone())
            .ok_or_else(|| diag("no_domain"))?;
        // Pin-verify the domain even for default limits: a stale plan
        // naming a nonexistent/replaced domain must not return Ok.
        {
            let abs = domain_abs(&domain).map_err(|_| diag("invalid_domain"))?;
            let dir = pinned_domain(&abs).map_err(|err| {
                if is_placement_changed(&err) {
                    diag("placement_changed:inode")
                } else {
                    diag("invalid_domain")
                }
            })?;
            dir.verify_unchanged(&abs).map_err(|err| {
                if is_placement_changed(&err) {
                    diag("placement_changed:inode")
                } else {
                    diag("invalid_domain")
                }
            })?;
        }
        if *limits != DomainLimits::default() {
            // Write + read-back on the dirfd-pinned domain (D80): a
            // directory replaced after the open refuses with
            // `placement_changed:inode` instead of writing limits into
            // the replacement.
            let abs = domain_abs(&domain).map_err(|_| diag("invalid_domain"))?;
            let dir = pinned_domain(&abs).map_err(|err| {
                if is_placement_changed(&err) {
                    diag("placement_changed:inode")
                } else {
                    diag("invalid_domain")
                }
            })?;
            apply_limits_pinned(&dir, &abs, limits).map_err(|err| {
                if is_placement_changed(&err) {
                    diag("placement_changed:inode")
                } else {
                    vec![Diagnostic {
                        code: format!("apply_limits_failed:{err}"),
                    }]
                }
            })?;
        }
        Ok(PreparedPlacement {
            control_boundary: plan
                .control_boundary
                .clone()
                .unwrap_or_else(|| domain.clone()),
            domain,
        })
    }
}

impl TerminalBackend for LinuxBackend {
    fn create_session(
        &self,
        req: &CreateTerminalRequest,
    ) -> Result<TerminalSessionId, PlatformError> {
        // v0.1 terminal creation is inseparable from launch: the pane,
        // its scope and the GO file (cwd/argv) are created together by
        // launch_agent_with_registration, which has no env parameter.
        // Refuse env outright instead of silently dropping it.
        if !req.env.is_empty() {
            return Err(unavailable(
                "terminal session env is not supported by this backend",
            ));
        }
        let record = self.launch_agent_with_registration(
            &req.agent,
            &req.cwd,
            &req.command,
            None,
            &Limits::default(),
            |_| Ok(()),
        )?;
        Ok(TerminalSessionId(record.tmux_session))
    }

    fn capture(&self, session: &TerminalSessionId, lines: usize) -> Result<String, PlatformError> {
        let (dir, slot) = self.find_slot_by_session(&session.0)?;
        let output = tmux::capture(&dir, &slot.pane_id, lines.max(1))?;
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn session_identity(
        &self,
        session: &TerminalSessionId,
    ) -> Result<Option<ProcessIdentity>, PlatformError> {
        let (_, slot) = self.find_slot_by_session(&session.0)?;
        identity_of(slot.record.root_pid)
    }

    fn session_alive(&self, session: &TerminalSessionId) -> bool {
        self.find_slot_by_session(&session.0)
            .is_ok_and(|(_, slot)| ownership::root_live(&slot.record).unwrap_or(false))
    }

    fn destroy_session(&self, session: &TerminalSessionId) -> Result<(), PlatformError> {
        let (dir, slot) = self.find_slot_by_session(&session.0)?;
        let mut command = tmux::command(&dir);
        command.args(["kill-session", "-t", &session.0]);
        let _ = crate::run_bounded(&mut command, crate::TMUX_TIMEOUT);
        let _ = slot;
        Ok(())
    }
}

impl LaunchBackend for LinuxBackend {
    fn spawn(&self, req: &SpawnRequest) -> Result<LaunchedWorkload, PlatformError> {
        match req.kind {
            LaunchKind::Terminal => {
                if !req.env.is_empty() {
                    return Err(unavailable(
                        "terminal session env is not supported by this backend",
                    ));
                }
                let record = self.launch_agent_with_registration(
                    &req.agent,
                    &req.cwd,
                    &req.command,
                    None,
                    &Limits::default(),
                    |_| Ok(()),
                )?;
                let identity = identity_of(record.root_pid)?
                    .ok_or_else(|| other("terminal workload exited during spawn"))?;
                Ok(LaunchedWorkload {
                    identity,
                    domain: DomainId(record.cgroup.clone()),
                })
            }
            LaunchKind::DaemonSpawn => {
                if !req.owner_nonce_hex.is_empty() {
                    return Err(unavailable(
                        "daemon spawn does not accept an owner nonce",
                    ));
                }
                if req.command.first().is_some_and(String::is_empty) || req.command.is_empty() {
                    return Err(other("empty workload command"));
                }
                let abs = domain_abs(&req.domain)?;
                let dir = pinned_domain(&abs)?;
                dir.verify_unchanged(&abs)?;
                let procs = dir.path().join("cgroup.procs");
                let mut command = Command::new(&req.command[0]);
                command
                    .args(&req.command[1..])
                    .current_dir(&req.cwd)
                    .envs(req.env.iter().map(|(k, v)| (k, v)));
                // SAFETY: the closure writes only this child's own pid
                // (written by the kernel as "0" for the fork child of
                // the spawning thread) to the pre-opened cgroup.procs
                // fd; it calls only async-signal-safe write(2).
                let procs_file = fs::OpenOptions::new()
                    .write(true)
                    .open(&procs)
                    .map_err(|e| io_error(&procs, e))?;
                unsafe {
                    use std::os::fd::AsRawFd;
                    command.pre_exec(move || {
                        if libc::write(procs_file.as_raw_fd(), b"0".as_ptr().cast(), 1) == 1 {
                            Ok(())
                        } else {
                            Err(std::io::Error::last_os_error())
                        }
                    });
                }
                let mut child = command
                    .spawn()
                    .map_err(|e| io_error(Path::new(&req.command[0]), e))?;
                let identity = match identity_of(child.id()) {
                    Ok(Some(identity)) => identity,
                    Ok(None) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(other("spawned workload exited immediately"));
                    }
                    Err(err) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(err);
                    }
                };
                Ok(LaunchedWorkload {
                    identity,
                    domain: req.domain.clone(),
                })
            }
            LaunchKind::InPlaceExec => {
                Err(unavailable("in-place exec is exec_in_place, not spawn"))
            }
            LaunchKind::None => Err(unavailable("launch kind none spawns nothing")),
        }
    }

    fn exec_in_place(&self, req: &SpawnRequest) -> Result<(), PlatformError> {
        if req.kind != LaunchKind::InPlaceExec {
            return Err(other(format!(
                "exec_in_place requires InPlaceExec kind, got {:?}",
                req.kind
            )));
        }
        if req.command.is_empty() {
            return Err(other("empty workload command"));
        }
        let abs = domain_abs(&req.domain)?;
        let dir = pinned_domain(&abs)?;
        dir.verify_unchanged(&abs)?;
        let procs = dir.path().join("cgroup.procs");
        fs::write(&procs, format!("{}", std::process::id())).map_err(|e| io_error(&procs, e))?;
        let mut command = Command::new(&req.command[0]);
        command
            .args(&req.command[1..])
            .current_dir(&req.cwd)
            .envs(req.env.iter().map(|(k, v)| (k, v)));
        let err = command.exec();
        Err(io_error(Path::new(&req.command[0]), err))
    }

    fn exited(&self, workload: &LaunchedWorkload) -> Result<bool, PlatformError> {
        if let Ok((_, slot)) = self.find_slot_by_root_pid(workload.identity.pid) {
            return self.agent_exited(&slot.record);
        }
        Ok(identity_of(workload.identity.pid)?.map_or(true, |current| {
            current.start_token != workload.identity.start_token
        }))
    }

    fn exit_code(&self, workload: &LaunchedWorkload) -> Metric<i32> {
        match self.find_slot_by_root_pid(workload.identity.pid) {
            Ok((_, slot)) => self
                .agent_exit_code(&slot.record)
                .unwrap_or(Metric::Unavailable),
            Err(_) => Metric::Unavailable,
        }
    }
}

impl PlatformBackend for LinuxBackend {
    fn resources(&self) -> &dyn ResourceDomainBackend {
        self
    }
    fn processes(&self) -> &dyn ProcessCatalog {
        self
    }
    fn placement(&self) -> &dyn PlacementProber {
        self
    }
    fn terminal(&self) -> &dyn TerminalBackend {
        self
    }
    fn launch(&self) -> &dyn LaunchBackend {
        self
    }
}

#[cfg(test)]
mod contract_tests {
    use super::*;
    use crate::platform::LinuxBackend;
    use vivarium_core::runtime_model::PlatformCapability;

    /// Shared backend contract (PLATFORM_BACKEND §3): checks that are
    /// safe on any host — no units, no cgroup writes (placement
    /// prepare runs with default limits, which is a no-op).
    fn run_backend_contract<B: PlatformBackend>(make: impl Fn() -> B) {
        let backend = make();
        let boot = backend.processes().boot_id().expect("boot id");
        assert!(!boot.is_empty(), "boot id must be reported");
        assert_eq!(
            backend.processes().boot_id().unwrap(),
            boot,
            "boot id stable"
        );

        let host = backend.resources().host_memory().expect("host memory");
        assert!(host.total > 0, "host total reported");
        assert!(host.available <= host.total, "available within total");

        let _ = backend
            .resources()
            .pressure(PressureKind::Memory)
            .expect("host pressure call succeeds (metric may be unavailable)");

        assert!(
            backend
                .resources()
                .capabilities()
                .supported(PlatformCapability::ProcessStartIdentity),
            "process start identity must be supported"
        );

        assert_eq!(
            backend.processes().identity(0).unwrap(),
            None,
            "pid 0 has no identity"
        );

        // Auto probe: a backend may plan a placement or refuse with
        // frozen diagnostic codes (the Linux prober refuses e.g. a
        // non-sole harness-scope caller); both shapes are contractual.
        // When a plan is produced, prepare with default limits (a no-op
        // write) must succeed and name a domain. Nested plans are not
        // prepared by the Linux backend yet (probe-only stage), so the
        // prepare check applies to Standalone/Adopt plans.
        match backend.placement().probe(&PlacementContext {
            pid: std::process::id(),
            requested: None,
            tracks_pid: false,
            allow_parent_limit_escape: false,
            delegated_roots: Vec::new(),
            accepts_vivarium_kill: false,
            accepts_scope_termination: false,
        }) {
            Ok(plan) => {
                assert!(plan.kind != PlacementKind::Nested || plan.fingerprint.is_some());
                if plan.kind == PlacementKind::Standalone {
                    let prepared = backend
                        .placement()
                        .prepare(&plan, &DomainLimits::default())
                        .expect("prepare with default limits");
                    assert!(!prepared.domain.as_str().is_empty());
                }
            }
            Err(diagnostics) => {
                assert!(!diagnostics.is_empty(), "refusal carries codes");
                for diagnostic in &diagnostics {
                    assert!(
                        vivarium_core::runtime_model::PlacementDiagnostic::from_code(
                            &diagnostic.code
                        )
                        .is_some(),
                        "backend diagnostic must be a frozen code: {}",
                        diagnostic.code
                    );
                }
            }
        }
    }

    #[test]
    fn linux_backend_contract_safe_subset() {
        let dir = tempfile::tempdir().unwrap();
        run_backend_contract(|| {
            LinuxBackend::with_pane_executable(
                dir.path().join("p"),
                std::env::current_exe().unwrap(),
            )
            .unwrap()
        });
    }

    /// Test slice `MemoryMax` (512 MiB), as in tests/platform.rs.
    const TEST_SLICE_MAX_BYTES: &str = "536870912";

    fn test_slice_name() -> String {
        let salt = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        // `_` inside the unique part: each `-` is a systemd slice parent
        // level, so a dashed suffix leaves an empty per-run parent slice.
        format!("vvtest-p2backend-{}_{salt:x}.slice", std::process::id())
    }

    fn slice_control_group(name: &str) -> Option<String> {
        let output = std::process::Command::new("systemctl")
            .args(["--user", "show", "-p", "ControlGroup", "--value", name])
            .output()
            .ok()?;
        let group = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        (!group.is_empty()).then_some(group)
    }

    /// Create a transient `vvtest-*` slice (D78/D93): no unit file, no
    /// daemon-reload. Stopped (with its peak printed) by `SliceGuard`.
    fn start_test_slice(name: &str) {
        let output = std::process::Command::new("busctl")
            .args([
                "--user",
                "call",
                "org.freedesktop.systemd1",
                "/org/freedesktop/systemd1",
                "org.freedesktop.systemd1.Manager",
                "StartTransientUnit",
                "ssa(sv)a(sa(sv))",
                name,
                "fail",
                "2",
                "MemoryMax",
                "t",
                TEST_SLICE_MAX_BYTES,
                "MemorySwapMax",
                "t",
                "0",
                "0",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "transient slice {name} not started: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        // ControlGroup is reported before the cgroup directory exists;
        // wait until memory.peak (only present in a realized cgroup) reads.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let ready = slice_control_group(name).is_some_and(|group| {
                std::fs::read_to_string(
                    std::path::Path::new(cgroup::MOUNT)
                        .join(group.trim_start_matches('/'))
                        .join("memory.peak"),
                )
                .is_ok()
            });
            if ready {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "slice {name} cgroup not observed"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    struct SliceGuard(String);

    impl SliceGuard {
        fn new(name: String) -> Self {
            start_test_slice(&name);
            Self(name)
        }
    }

    impl Drop for SliceGuard {
        fn drop(&mut self) {
            if let Some(group) = slice_control_group(&self.0) {
                let peak = std::fs::read_to_string(
                    std::path::Path::new(cgroup::MOUNT)
                        .join(group.trim_start_matches('/'))
                        .join("memory.peak"),
                );
                if let Ok(peak) = peak {
                    println!(
                        "VVTEST_SLICE_PEAK slice={} peak_bytes={} max_bytes={}",
                        self.0,
                        peak.trim(),
                        TEST_SLICE_MAX_BYTES
                    );
                }
            }
            let _ = std::process::Command::new("systemctl")
                .args(["--user", "stop", &self.0])
                .output();
        }
    }

    /// The real `vivarium-pane` binary built alongside this test binary.
    /// Cargo also builds a libtest-harness copy named `vivarium_pane-<hash>`
    /// under `build/.../out/`; that copy rejects `--vivarium-pane`, so it
    /// must never be selected. The test binary itself likewise cannot
    /// dispatch `pane_entrypoint`. Fall back to `current_exe` only if no
    /// real pane binary is found (fails the launch loudly).
    fn pane_executable() -> std::path::PathBuf {
        let exe = std::env::current_exe().unwrap();
        if let Some(dir) = exe.parent() {
            let exact = |base: &std::path::Path| {
                let candidate = base.join("vivarium-pane");
                candidate.is_file().then_some(candidate)
            };
            if let Some(found) = exact(dir) {
                return found;
            }
            if dir.file_name().is_some_and(|n| n == "deps") {
                if let Some(found) = dir.parent().and_then(exact) {
                    return found;
                }
            }
            // Shared-target layout: walk up to the `debug` profile dir; the
            // real binary is `<profile>/vivarium-pane`.
            for anc in dir.ancestors() {
                if anc.file_name().is_some_and(|n| n == "debug") {
                    if let Some(found) = exact(anc) {
                        return found;
                    }
                    break;
                }
            }
        }
        if let Some(path) = std::env::var_os("CARGO_BIN_EXE_vivarium-pane") {
            let path = std::path::PathBuf::from(path);
            if path.is_file() {
                return path;
            }
        }
        exe
    }

    #[test]
    #[ignore = "needs tmux + a delegated systemd scope; D78 isolation (vvtest-*) required — run manually on a disposable host"]
    fn linux_terminal_contract_full() {
        let slice = test_slice_name();
        let _slice_guard = SliceGuard::new(slice.clone());
        let dir = tempfile::tempdir().unwrap();
        let backend = LinuxBackend::with_pane_executable_and_slice(
            dir.path().join("p"),
            pane_executable(),
            slice.clone(),
        )
        .unwrap();
        let session = backend
            .terminal()
            .create_session(&CreateTerminalRequest {
                agent: AgentId("vvtest-backend-contract".to_owned()),
                owner_nonce_hex: "00".repeat(32),
                cwd: dir.path().to_path_buf(),
                // Not "true": the workload must stay alive for the
                // identity/capture/destroy assertions below.
                command: vec!["sleep".to_owned(), "30".to_owned()],
                env: Vec::new(),
            })
            .unwrap();
        assert!(backend
            .terminal()
            .session_identity(&session)
            .unwrap()
            .is_some());
        let _ = backend.terminal().capture(&session, 10).unwrap();
        backend.terminal().destroy_session(&session).unwrap();
    }

    #[test]
    #[ignore = "creates a real cgroup under the host hierarchy; D78 isolation required — run manually on a disposable host"]
    fn linux_create_domain_contract() {
        let slice = test_slice_name();
        let _slice_guard = SliceGuard::new(slice.clone());
        let dir = tempfile::tempdir().unwrap();
        let backend = LinuxBackend::with_pane_executable_and_slice(
            dir.path().join("p"),
            pane_executable(),
            slice.clone(),
        )
        .unwrap();
        // The domain must live under the configured slice: remove_domain
        // refuses domains whose path has no slice component, so parent on
        // the slice's real ControlGroup (systemd inserts the dash-prefix
        // parent slices, so `<manager>/<leaf>` alone is not the cgroup path).
        let slice_group =
            slice_control_group(&slice).expect("test slice ControlGroup (systemd --user required)");
        let parent = DomainId(slice_group);
        let id = backend
            .resources()
            .create_domain(&CreateDomainRequest {
                parent: Some(parent),
                name: "vvtest-domain".to_owned(),
                limits: DomainLimits::default(),
            })
            .unwrap();
        assert!(
            id.as_str().contains(&slice),
            "domain {id:?} is not under the test slice {slice}"
        );
        backend.resources().remove_domain(&id).unwrap();
    }

    fn nested_plan(kill: bool, scope: bool) -> PlacementPlan {
        PlacementPlan {
            kind: PlacementKind::Nested,
            host_domain: Some(DomainId("/".to_owned())),
            control_boundary: Some(DomainId("/vivarium".to_owned())),
            admission_domains: Vec::new(),
            accounting_domain: Some(DomainId("/vivarium/workload".to_owned())),
            host_oom_policy: Some("continue".to_owned()),
            fingerprint: None,
            forced_in_place_exec: false,
            accepts_vivarium_kill: kill,
            accepts_scope_termination: scope,
            probe_pid: std::process::id(),
            probe_requested: Some(PlacementKind::Nested),
            probe_tracks_pid: false,
            probe_allow_parent_limit_escape: false,
            probe_delegated_roots: Vec::new(),
        }
    }

    #[test]
    fn pressure_sample_one_unreadable_limit_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let domain = DomainId("/fake".to_owned());
        // Finite max, high file missing: must be Unavailable, never the
        // finite max masquerading as the effective limit.
        fs::write(root.join("memory.max"), "1048576\n").unwrap();
        fs::write(root.join("memory.current"), "100\n").unwrap();
        fs::write(root.join("memory.events"), "").unwrap();
        let sample = pressure_sample_at(root, &domain);
        assert_eq!(sample.effective_limit_bytes, Metric::Unavailable);
        // Unlimited max + missing high: still Unavailable, not Value(MAX).
        fs::write(root.join("memory.max"), "max\n").unwrap();
        let sample = pressure_sample_at(root, &domain);
        assert_eq!(sample.effective_limit_bytes, Metric::Unavailable);
        // Both present and unlimited: documented Value(MAX) sentinel.
        fs::write(root.join("memory.high"), "max\n").unwrap();
        let sample = pressure_sample_at(root, &domain);
        assert_eq!(sample.effective_limit_bytes, Metric::Value(u64::MAX));
        // Both finite: the smaller wins.
        fs::write(root.join("memory.max"), "2048\n").unwrap();
        fs::write(root.join("memory.high"), "1024\n").unwrap();
        let sample = pressure_sample_at(root, &domain);
        assert_eq!(sample.effective_limit_bytes, Metric::Value(1024));
    }

    #[test]
    fn read_core_limits_propagates_errors_instead_of_unlimited() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // Absent knobs read as unset (controller inactive), not errors.
        let limits = read_core_limits(root).unwrap();
        assert_eq!(limits.memory_max_bytes, None);
        // "max" is unlimited; a finite value round-trips.
        fs::write(root.join("memory.max"), "max\n").unwrap();
        fs::write(root.join("memory.high"), "2048\n").unwrap();
        let limits = read_core_limits(root).unwrap();
        assert_eq!(limits.memory_max_bytes, None);
        assert_eq!(limits.memory_high_bytes, Some(2048));
        // Garbage content is an error, never silently unlimited.
        fs::write(root.join("memory.max"), "garbage\n").unwrap();
        assert!(read_core_limits(root).is_err());
        fs::write(root.join("memory.max"), "max\n").unwrap();
        fs::write(root.join("cpu.weight"), "heavy\n").unwrap();
        assert!(read_core_limits(root).is_err());
    }

    #[test]
    fn admission_snapshot_honours_requested_domains() {
        let dir = tempfile::tempdir().unwrap();
        let backend = LinuxBackend::with_pane_executable(
            dir.path().join("p"),
            std::env::current_exe().unwrap(),
        )
        .unwrap();
        // A request naming only a bogus domain comes back empty — the
        // requested list scopes the result (trait contract), it is not
        // a hint the backend may ignore for a full walk plus host.
        let bogus = backend
            .resources()
            .admission_snapshot(&[DomainId("/vvtest-no-such-domain".to_owned())])
            .unwrap();
        assert!(
            bogus.is_empty(),
            "bogus-only request must scope to empty, got {} snapshots",
            bogus.len()
        );
        // Requesting "/" yields exactly the host snapshot.
        let host_only = backend
            .resources()
            .admission_snapshot(&[DomainId("/".to_owned())])
            .unwrap();
        assert_eq!(host_only.len(), 1);
        assert_eq!(host_only[0].domain.as_str(), "/");
        // Empty request keeps the legacy full walk (host present).
        let all = backend.resources().admission_snapshot(&[]).unwrap();
        assert!(all.iter().any(|s| s.domain.as_str() == "/"));
    }

    #[test]
    fn prepare_refuses_nested_memory_max_without_full_consent() {
        let dir = tempfile::tempdir().unwrap();
        let backend = LinuxBackend::with_pane_executable(
            dir.path().join("p"),
            std::env::current_exe().unwrap(),
        )
        .unwrap();
        let limits = DomainLimits {
            memory_max_bytes: Some(1024 * 1024),
            ..DomainLimits::default()
        };
        for (kill, scope) in [(false, false), (true, false), (false, true)] {
            let err = backend
                .placement()
                .prepare(&nested_plan(kill, scope), &limits)
                .unwrap_err();
            assert_eq!(
                err.iter().map(|d| d.code.as_str()).collect::<Vec<_>>(),
                vec!["hard_limit_not_accepted"],
                "consent kill={kill} scope={scope} must refuse a Nested memory.max"
            );
            #[cfg(feature = "fake-backend")]
            {
                use crate::backend::fake::FakeBackend;
                let fake = FakeBackend::new();
                let ferr = fake
                    .placement()
                    .prepare(&nested_plan(kill, scope), &limits)
                    .unwrap_err();
                assert_eq!(
                    ferr.iter().map(|d| d.code.as_str()).collect::<Vec<_>>(),
                    vec!["hard_limit_not_accepted"],
                    "fake consent kill={kill} scope={scope}"
                );
            }
        }
        // Full consent passes the D77 gate (then hits the existing
        // not-implemented refusal, as before).
        let err = backend
            .placement()
            .prepare(&nested_plan(true, true), &limits)
            .unwrap_err();
        assert_eq!(
            err.iter().map(|d| d.code.as_str()).collect::<Vec<_>>(),
            vec!["nested_prepare_not_implemented"]
        );
    }

    fn spawn_request(kind: LaunchKind) -> SpawnRequest {
        SpawnRequest {
            domain: DomainId("/".to_owned()),
            agent: AgentId("vvtest-item7".to_owned()),
            owner_nonce_hex: String::new(),
            cwd: std::env::temp_dir(),
            command: vec!["/bin/true".to_owned()],
            env: Vec::new(),
            kind,
        }
    }

    #[test]
    fn exec_in_place_rejects_wrong_kind() {
        let dir = tempfile::tempdir().unwrap();
        let backend = LinuxBackend::with_pane_executable(
            dir.path().join("p"),
            std::env::current_exe().unwrap(),
        )
        .unwrap();
        let err = backend
            .launch()
            .exec_in_place(&spawn_request(LaunchKind::Terminal))
            .unwrap_err();
        assert!(
            err.to_string().contains("InPlaceExec"),
            "kind mismatch must be refused by kind, got: {err}"
        );
    }

    #[test]
    fn adopt_prepare_refused() {
        let dir = tempfile::tempdir().unwrap();
        let backend = LinuxBackend::with_pane_executable(
            dir.path().join("p"),
            std::env::current_exe().unwrap(),
        )
        .unwrap();
        let mut plan = nested_plan(false, false);
        plan.kind = PlacementKind::Adopt;
        plan.fingerprint = None;
        let err = backend
            .placement()
            .prepare(&plan, &DomainLimits::default())
            .unwrap_err();
        assert_eq!(
            err.iter().map(|d| d.code.as_str()).collect::<Vec<_>>(),
            vec!["adopt_prepare_refused"]
        );
    }

    #[cfg(feature = "fake-backend")]
    #[test]
    fn fake_env_and_kind_refusals() {
        use crate::backend::fake::FakeBackend;
        let fake = FakeBackend::new();
        let mut req = spawn_request(LaunchKind::Terminal);
        req.env = vec![("VVTEST_X".to_owned(), "1".to_owned())];
        let err = fake.launch().spawn(&req).unwrap_err();
        assert!(err.to_string().contains("env"), "spawn env must refuse: {err}");
        let err = fake
            .launch()
            .exec_in_place(&spawn_request(LaunchKind::DaemonSpawn))
            .unwrap_err();
        assert!(
            err.to_string().contains("InPlaceExec"),
            "fake exec_in_place kind must refuse: {err}"
        );
        let session_err = fake
            .terminal()
            .create_session(&CreateTerminalRequest {
                agent: AgentId("vvtest-item7".to_owned()),
                owner_nonce_hex: "00".repeat(32),
                cwd: std::env::temp_dir(),
                command: vec!["true".to_owned()],
                env: vec![("VVTEST_X".to_owned(), "1".to_owned())],
            })
            .unwrap_err();
        assert!(
            session_err.to_string().contains("env"),
            "create_session env must refuse: {session_err}"
        );
    }

    #[test]
    fn prepare_rejects_plan_naming_nonexistent_domain() {
        // Even with default limits, prepare must pin-verify the plan
        // domain instead of blindly accepting a stale plan.
        let dir = tempfile::tempdir().unwrap();
        let backend = LinuxBackend::with_pane_executable(
            dir.path().join("p"),
            std::env::current_exe().unwrap(),
        )
        .unwrap();
        let mut plan = nested_plan(false, false);
        plan.kind = PlacementKind::Standalone;
        plan.accounting_domain = Some(DomainId("/vvtest-nonexistent-domain".to_owned()));
        plan.control_boundary = None;
        plan.fingerprint = None;
        let err = backend
            .placement()
            .prepare(&plan, &DomainLimits::default())
            .unwrap_err();
        assert_eq!(
            err.iter().map(|d| d.code.as_str()).collect::<Vec<_>>(),
            vec!["invalid_domain"]
        );
    }

    #[test]
    fn trait_ops_refuse_domains_outside_control_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let backend = LinuxBackend::with_pane_executable(
            dir.path().join("p"),
            std::env::current_exe().unwrap(),
        )
        .unwrap();
        let root = DomainId("/".to_owned());
        let limits = DomainLimits {
            memory_max_bytes: Some(1024 * 1024),
            ..DomainLimits::default()
        };
        let err = backend.resources().apply_limits(&root, &limits).unwrap_err();
        assert!(
            err.to_string().contains("outside control boundary"),
            "apply_limits(/) must refuse by boundary, got: {err}"
        );
        let err = backend.resources().kill_tree(&root).unwrap_err();
        assert!(
            err.to_string().contains("outside control boundary"),
            "kill_tree(/) must refuse by boundary, got: {err}"
        );
        let err = backend
            .resources()
            .create_domain(&CreateDomainRequest {
                parent: None,
                name: "vvtest-boundary".to_owned(),
                limits: DomainLimits::default(),
            })
            .unwrap_err();
        assert!(
            err.to_string().contains("outside control boundary"),
            "create_domain at cgroup root must refuse by boundary, got: {err}"
        );
    }

    /// Dirfd-pinned write/kill refusal on a temp-dir fake cgroup tree:
    /// the domain directory is replaced between the pinned open and the
    /// write, and every writing operation must refuse with
    /// `placement_changed:inode` without touching the replacement.
    mod pinned_tests {
        use super::*;

        const MIB: u64 = 1024 * 1024;

        fn fake_domain(root: &Path) -> PathBuf {
            let dom = root.join(cgroup::VIVARIUM_SLICE).join("agent-a.scope");
            fs::create_dir_all(dom.join("sub")).unwrap();
            for (name, text) in [
                ("memory.max", "max"),
                ("memory.high", "max"),
                ("memory.current", "1000"),
                ("memory.reclaim", ""),
                ("cgroup.kill", ""),
                ("cgroup.freeze", "0"),
                ("cgroup.events", "populated 0\nfrozen 0\n"),
                ("cgroup.procs", "4242\n"),
                ("cgroup.subtree_control", ""),
            ] {
                fs::write(dom.join(name), text).unwrap();
            }
            fs::write(dom.join("sub/cgroup.procs"), "777\n").unwrap();
            dom
        }

        fn replace_domain(abs: &Path) -> PathBuf {
            let old = abs.with_extension("old");
            fs::rename(abs, &old).unwrap();
            fs::create_dir(abs).unwrap();
            for (name, text) in [
                ("memory.max", "max"),
                ("memory.high", "max"),
                ("memory.current", "1000"),
                ("memory.reclaim", ""),
                ("cgroup.kill", ""),
                ("cgroup.freeze", "0"),
                ("cgroup.events", "populated 0\nfrozen 0\n"),
                ("cgroup.procs", "4242\n"),
                ("cgroup.subtree_control", ""),
            ] {
                fs::write(abs.join(name), text).unwrap();
            }
            old
        }

        fn assert_placement_changed<T: std::fmt::Debug>(result: &Result<T, PlatformError>) {
            let err = result.as_ref().unwrap_err();
            assert!(
                err.to_string().contains("placement_changed:inode"),
                "expected placement_changed:inode refusal, got {err}"
            );
        }

        #[test]
        fn apply_limits_refuses_replaced_directory() {
            let dir = tempfile::tempdir().unwrap();
            let abs = fake_domain(dir.path());
            let pinned = pinned_domain(&abs).unwrap();
            let old = replace_domain(&abs);
            let limits = DomainLimits {
                memory_max_bytes: Some(MIB),
                ..DomainLimits::default()
            };
            assert_placement_changed(&apply_limits_pinned(&pinned, &abs, &limits));
            // Neither the replacement nor the replaced directory was written.
            assert_eq!(fs::read_to_string(abs.join("memory.max")).unwrap(), "max");
            assert_eq!(fs::read_to_string(old.join("memory.max")).unwrap(), "max");
        }

        #[test]
        fn apply_limits_succeeds_when_unchanged() {
            let dir = tempfile::tempdir().unwrap();
            let abs = fake_domain(dir.path());
            let pinned = pinned_domain(&abs).unwrap();
            let limits = DomainLimits {
                memory_max_bytes: Some(MIB),
                ..DomainLimits::default()
            };
            let effective = apply_limits_pinned(&pinned, &abs, &limits).unwrap();
            assert_eq!(effective.effective.memory_max_bytes, Some(MIB));
            assert_eq!(
                fs::read_to_string(abs.join("memory.max")).unwrap(),
                MIB.to_string()
            );
        }

        #[test]
        fn kill_tree_refuses_replaced_directory() {
            let dir = tempfile::tempdir().unwrap();
            let abs = fake_domain(dir.path());
            let pinned = pinned_domain(&abs).unwrap();
            replace_domain(&abs);
            assert_placement_changed(&kill_tree_pinned(&pinned, &abs));
            assert_eq!(fs::read_to_string(abs.join("cgroup.kill")).unwrap(), "");
        }

        #[test]
        fn kill_tree_succeeds_when_unchanged() {
            let dir = tempfile::tempdir().unwrap();
            let abs = fake_domain(dir.path());
            let pinned = pinned_domain(&abs).unwrap();
            let outcome = kill_tree_pinned(&pinned, &abs).unwrap();
            assert_eq!(fs::read_to_string(abs.join("cgroup.kill")).unwrap(), "1");
            assert_eq!(outcome.descendants_left, 2);
        }

        #[test]
        fn reclaim_refuses_replaced_directory() {
            let dir = tempfile::tempdir().unwrap();
            let abs = fake_domain(dir.path());
            let pinned = pinned_domain(&abs).unwrap();
            replace_domain(&abs);
            assert_placement_changed(&reclaim_pinned(&pinned, &abs, 512));
            assert_eq!(fs::read_to_string(abs.join("memory.reclaim")).unwrap(), "");
        }

        #[test]
        fn reclaim_succeeds_when_unchanged() {
            let dir = tempfile::tempdir().unwrap();
            let abs = fake_domain(dir.path());
            let pinned = pinned_domain(&abs).unwrap();
            // The fake memory.current never changes, so freed reads back 0.
            assert_eq!(
                reclaim_pinned(&pinned, &abs, 512).unwrap(),
                Metric::Value(0)
            );
        }

        #[test]
        fn freeze_refuses_replaced_directory() {
            let dir = tempfile::tempdir().unwrap();
            let abs = fake_domain(dir.path());
            let pinned = pinned_domain(&abs).unwrap();
            replace_domain(&abs);
            assert_placement_changed(&freeze_pinned(&pinned, &abs, true));
            assert_eq!(fs::read_to_string(abs.join("cgroup.freeze")).unwrap(), "0");
        }

        #[test]
        fn remove_refuses_replaced_directory() {
            let dir = tempfile::tempdir().unwrap();
            let abs = fake_domain(dir.path());
            let pinned = pinned_domain(&abs).unwrap();
            replace_domain(&abs);
            assert_placement_changed(&remove_domain_pinned(&pinned, &abs, &dir.path().join(cgroup::VIVARIUM_SLICE)));
            assert!(abs.is_dir(), "replacement directory must survive");
        }

        #[test]
        fn remove_refuses_domain_outside_boundary_even_with_slice_component() {
            // The old check only asked whether some component equals the
            // slice name; a lookalike tree elsewhere must now refuse by
            // real path prefix and survive untouched.
            let dir = tempfile::tempdir().unwrap();
            let other_root = dir.path().join("other");
            let abs = fake_domain(&other_root);
            let pinned = pinned_domain(&abs).unwrap();
            let boundary = dir.path().join(cgroup::VIVARIUM_SLICE);
            let err = remove_domain_pinned(&pinned, &abs, &boundary).unwrap_err();
            assert!(
                err.to_string().contains("outside control boundary"),
                "got: {err}"
            );
            assert!(abs.is_dir(), "outside-boundary domain must survive");
        }

        #[test]
        fn remove_succeeds_when_unchanged_and_empty() {
            // A real cgroup dir holds only kernfs files (which do not block
            // rmdir); a fake tree must therefore be literally empty for the
            // success path, and `populated` then reads as unavailable->false.
            let dir = tempfile::tempdir().unwrap();
            let abs = dir
                .path()
                .join(cgroup::VIVARIUM_SLICE)
                .join("agent-a.scope");
            fs::create_dir_all(&abs).unwrap();
            let pinned = pinned_domain(&abs).unwrap();
            remove_domain_pinned(&pinned, &abs, &dir.path().join(cgroup::VIVARIUM_SLICE)).unwrap();
            assert!(!abs.exists());
        }

        #[test]
        fn create_domain_at_rolls_back_on_apply_failure() {
            let dir = tempfile::tempdir().unwrap();
            let parent = dir.path().join(cgroup::VIVARIUM_SLICE);
            fs::create_dir(&parent).unwrap();
            // cpu_weight 0 fails cgroup::apply_limits validation.
            let limits = DomainLimits {
                cpu_weight: Some(0),
                ..DomainLimits::default()
            };
            let err = create_domain_at(&parent, "agent-rollback.scope", &limits).unwrap_err();
            assert!(
                err.to_string().contains("invalid cgroup CPU limit"),
                "got: {err}"
            );
            assert!(
                !parent.join("agent-rollback.scope").exists(),
                "partially created domain must be rolled back"
            );
        }

        #[test]
        fn rollback_created_dir_reports_failed_rollback() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("stuck");
            fs::create_dir(&path).unwrap();
            fs::write(path.join("child"), "x").unwrap();
            let err = rollback_created_dir(&path, other("original failure"));
            let text = err.to_string();
            assert!(text.contains("original failure"), "{text}");
            assert!(text.contains("rollback"), "rollback failure must be reported: {text}");
            assert!(path.is_dir(), "failed rollback leaves the dir for diagnosis");
            // Successful rollback returns the original error unchanged.
            let empty = dir.path().join("empty");
            fs::create_dir(&empty).unwrap();
            let err = rollback_created_dir(&empty, other("original failure"));
            assert_eq!(err.to_string(), "original failure");
            assert!(!empty.exists());
        }

        #[test]
        fn create_domain_at_uses_pinned_parent() {
            let dir = tempfile::tempdir().unwrap();
            let parent = dir.path().join(cgroup::VIVARIUM_SLICE);
            fs::create_dir(&parent).unwrap();
            let created =
                create_domain_at(&parent, "agent-b.scope", &DomainLimits::default()).unwrap();
            assert!(created.is_dir());
            for name in ["../escape", "..", "", "a/b"] {
                let err = create_domain_at(&parent, name, &DomainLimits::default()).unwrap_err();
                assert!(
                    err.to_string().contains("invalid domain name"),
                    "{name}: {err}"
                );
            }
        }
    }

    #[cfg(feature = "fake-backend")]
    mod fake_contract {
        use super::super::fake::{FakeBackend, PressureField};
        use super::*;
        use crate::backend::adapter::CorePlatformAdapter;
        use vivarium_core::admission::{Admission, AdmissionSample};
        use vivarium_core::config::AdmissionConfig;
        use vivarium_core::runtime_model::{
            check_platform_capabilities, CapabilityStatus, Placement, PlatformCapability,
            PlatformFeature,
        };
        use vivarium_core::Platform;

        #[test]
        fn fake_backend_contract() {
            run_backend_contract(FakeBackend::new);
        }

        #[test]
        fn every_pressure_read_can_be_programmed_unavailable() {
            let domain = DomainId("/fake.slice".to_owned());
            for field in [
                PressureField::Usage,
                PressureField::Limit,
                PressureField::Events,
                PressureField::Psi,
                PressureField::Reclaim,
            ] {
                let fake = FakeBackend::new();
                fake.set_domain_unavailable(&domain, field);
                let sample = fake.resources().pressure_sample(&domain).unwrap();
                match field {
                    PressureField::Usage => {
                        assert_eq!(sample.memory_current_bytes, Metric::Unavailable)
                    }
                    PressureField::Limit => {
                        assert_eq!(sample.effective_limit_bytes, Metric::Unavailable)
                    }
                    PressureField::Events => {
                        assert_eq!(sample.events_high, Metric::Unavailable);
                        assert_eq!(sample.events_max, Metric::Unavailable);
                        assert_eq!(sample.events_oom, Metric::Unavailable);
                        assert_eq!(sample.events_oom_kill, Metric::Unavailable);
                    }
                    PressureField::Psi => assert_eq!(sample.psi_memory, Metric::Unavailable),
                    PressureField::Reclaim => {
                        assert_eq!(
                            fake.resources().reclaim(&domain, 1024).unwrap(),
                            Metric::Unavailable
                        )
                    }
                }
            }
        }

        #[test]
        fn psi_only_unavailable_domain_is_still_decidable() {
            let fake = FakeBackend::new();
            let domain = DomainId("/fake.slice".to_owned());
            fake.set_domain_unavailable(&domain, PressureField::Psi);
            let sample = fake.resources().pressure_sample(&domain).unwrap();
            assert_eq!(sample.psi_memory, Metric::Unavailable);
            assert!(matches!(sample.memory_current_bytes, Metric::Value(_)));
            assert!(matches!(sample.effective_limit_bytes, Metric::Value(_)));

            let adapter = CorePlatformAdapter::from_backend(fake);
            let mut sample = AdmissionSample::from_domains(
                adapter.host_memory().unwrap(),
                adapter.admission_domains(),
            );
            sample.memory_psi = Metric::Unavailable;
            let admission = Admission::new(AdmissionConfig::default());
            let decision = admission.check_memory(&sample, Some(64 * 1024 * 1024));
            assert!(decision.fits(), "PSI-only unavailable must still admit");
        }

        #[test]
        fn usage_unavailable_domain_refuses_admission() {
            let fake = FakeBackend::new();
            let domain = DomainId("/fake.slice".to_owned());
            fake.set_domain_unavailable(&domain, PressureField::Usage);
            let sample = fake.resources().pressure_sample(&domain).unwrap();
            assert_eq!(sample.memory_current_bytes, Metric::Unavailable);

            let adapter = CorePlatformAdapter::from_backend(fake);
            let sample = AdmissionSample::from_domains(
                adapter.host_memory().unwrap(),
                adapter.admission_domains(),
            );
            assert!(sample.domain_metrics_unavailable());
            let admission = Admission::new(AdmissionConfig::default());
            let decision = admission.check_memory(&sample, Some(64 * 1024 * 1024));
            assert!(!decision.fits(), "usage-unavailable domain must refuse");
        }

        #[test]
        fn missing_capability_produces_platform_capability_missing() {
            let fake = FakeBackend::new();
            fake.set_capability(
                PlatformCapability::HardMemoryLimit,
                CapabilityStatus::Unsupported,
            );
            let caps = fake.resources().capabilities().platform;
            let err = check_platform_capabilities(
                &caps,
                Placement::Standalone,
                PlatformFeature::HardLimit,
            )
            .unwrap_err();
            let codes: Vec<String> = err.iter().map(|d| d.code()).collect();
            assert!(
                codes.contains(&"platform_capability_missing:hard_memory_limit".to_owned()),
                "expected capability diagnostic, got {codes:?}"
            );
        }
    }
}
