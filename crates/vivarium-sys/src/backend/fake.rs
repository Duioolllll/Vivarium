//! Deterministic in-memory fake backend (`fake-backend` feature).
//!
//! Every §2.11 pressure read can be programmed to `Unavailable`
//! independently via [`PressureField`], so contract tests can check
//! both "PSI-only unavailable is still decidable" and "usage
//! unavailable refuses admission".

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use vivarium_core::admission::MemoryControl;
use vivarium_core::runtime_model::{CapabilityStatus, PlatformCapabilities, PlatformCapability};
use vivarium_core::{
    AgentId, Capabilities, HostMemory, Limits, MemoryEvents, Metric, OwnershipRecord, Platform,
    PlatformError, PressureControls, Psi, PsiResource,
};

use super::adapter::{trait_cgroup_limits, trait_snapshots, CorePlatformAdapter};
use super::{
    AdmissionDomainSnapshot, BackendCapabilities, CreateDomainRequest, CreateTerminalRequest,
    Diagnostic, DomainId, DomainLimits, DomainPressureSample, DomainUsage, EffectiveLimits,
    KillOutcome, LaunchBackend, LaunchKind, LaunchedWorkload, PlacementContext, PlacementKind,
    PlacementPlan, PlacementProber, PlatformBackend, PreparedPlacement, PressureKind,
    ProcessCatalog, ProcessIdentity, ProcessSignal, ResourceDomainBackend, SpawnRequest,
    TerminalBackend, TerminalSessionId,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PressureField {
    Usage,
    Limit,
    Events,
    Psi,
    Reclaim,
}

#[derive(Debug, Clone)]
struct FakeDomain {
    limits: DomainLimits,
    current: u64,
    populated: bool,
    frozen: bool,
    events: (u64, u64, u64, u64), // high, max, oom, oom_kill
    unavailable: BTreeSet<PressureField>,
}

#[derive(Debug, Clone)]
struct FakeProcess {
    identity: ProcessIdentity,
    alive: bool,
    parent: Option<u32>,
}

#[derive(Debug, Clone)]
struct FakeWorkload {
    exit_code: Metric<i32>,
}

pub struct FakeBackend {
    state: Mutex<FakeState>,
}

struct FakeState {
    capabilities: BackendCapabilities,
    domains: BTreeMap<DomainId, FakeDomain>,
    host_memory: HostMemory,
    host_psi: Metric<Psi>,
    processes: BTreeMap<u32, FakeProcess>,
    next_pid: u32,
    terminals: BTreeMap<TerminalSessionId, u32>,
    workloads: BTreeMap<u32, FakeWorkload>,
    placement_plan: Option<PlacementPlan>,
    exec_intents: Vec<SpawnRequest>,
}

fn all_supported() -> PlatformCapabilities {
    let mut caps = PlatformCapabilities::new();
    for capability in PlatformCapability::ALL {
        caps.insert(capability, CapabilityStatus::Supported);
    }
    caps
}

impl FakeBackend {
    pub fn new() -> Self {
        let mut state = FakeState {
            capabilities: BackendCapabilities {
                core: Capabilities {
                    cgroup2: true,
                    delegated_memory: true,
                    delegated_pids: true,
                    delegated_cpu: true,
                    delegated_io: true,
                    memory_reclaim: true,
                    cgroup_kill: true,
                    cgroup_freeze: true,
                    psi: true,
                    swap: true,
                },
                platform: all_supported(),
            },
            domains: BTreeMap::new(),
            host_memory: HostMemory {
                total: 16 * 1024 * 1024 * 1024,
                available: 8 * 1024 * 1024 * 1024,
                swap_total: 2 * 1024 * 1024 * 1024,
                swap_free: 2 * 1024 * 1024 * 1024,
            },
            host_psi: Metric::Value(Psi::default()),
            processes: BTreeMap::new(),
            next_pid: 40_000,
            terminals: BTreeMap::new(),
            workloads: BTreeMap::new(),
            placement_plan: None,
            exec_intents: Vec::new(),
        };
        state.domains.insert(
            DomainId("/fake.slice".to_owned()),
            FakeDomain {
                limits: DomainLimits {
                    memory_max_bytes: Some(16 * 1024 * 1024 * 1024),
                    ..DomainLimits::default()
                },
                current: 1024 * 1024 * 1024,
                populated: true,
                frozen: false,
                events: (0, 0, 0, 0),
                unavailable: BTreeSet::new(),
            },
        );
        Self {
            state: Mutex::new(state),
        }
    }

    pub fn set_capability(&self, capability: PlatformCapability, status: CapabilityStatus) {
        let mut state = self.state.lock().unwrap();
        state.capabilities.platform.insert(capability, status);
    }

    pub fn set_core_capabilities(&self, core: Capabilities) {
        self.state.lock().unwrap().capabilities.core = core;
    }

    pub fn add_domain(&self, domain: DomainId, limits: DomainLimits, current: u64) -> DomainId {
        let mut state = self.state.lock().unwrap();
        state.domains.insert(
            domain.clone(),
            FakeDomain {
                limits,
                current,
                populated: true,
                frozen: false,
                events: (0, 0, 0, 0),
                unavailable: BTreeSet::new(),
            },
        );
        domain
    }

    pub fn set_domain_usage(&self, domain: &DomainId, current: u64) {
        if let Some(fake) = self.state.lock().unwrap().domains.get_mut(domain) {
            fake.current = current;
        }
    }

    pub fn set_domain_unavailable(&self, domain: &DomainId, field: PressureField) {
        if let Some(fake) = self.state.lock().unwrap().domains.get_mut(domain) {
            fake.unavailable.insert(field);
        }
    }

    pub fn clear_domain_unavailable(&self, domain: &DomainId, field: PressureField) {
        if let Some(fake) = self.state.lock().unwrap().domains.get_mut(domain) {
            fake.unavailable.remove(&field);
        }
    }

    pub fn set_host_memory(&self, memory: HostMemory) {
        self.state.lock().unwrap().host_memory = memory;
    }

    pub fn set_host_psi(&self, psi: Metric<Psi>) {
        self.state.lock().unwrap().host_psi = psi;
    }

    pub fn add_fake_process(&self, pid: u32) -> ProcessIdentity {
        self.add_fake_process_with_parent(pid, None)
    }

    pub fn add_fake_process_with_parent(&self, pid: u32, parent: Option<u32>) -> ProcessIdentity {
        let identity = ProcessIdentity {
            pid,
            boot_id: "fake-boot-id".to_owned(),
            start_token: format!("start-{pid}"),
            uid: Some(1000),
            exe: Some(PathBuf::from("/fake/agent")),
            domain_rel: Some("/fake.slice".to_owned()),
        };
        self.state.lock().unwrap().processes.insert(
            pid,
            FakeProcess {
                identity: identity.clone(),
                alive: true,
                parent,
            },
        );
        identity
    }

    pub fn set_process_alive(&self, pid: u32, alive: bool) {
        if let Some(process) = self.state.lock().unwrap().processes.get_mut(&pid) {
            process.alive = alive;
        }
    }

    pub fn set_placement_plan(&self, plan: PlacementPlan) {
        self.state.lock().unwrap().placement_plan = Some(plan);
    }

    pub fn set_workload_exit(&self, pid: u32, code: Metric<i32>) {
        self.state
            .lock()
            .unwrap()
            .workloads
            .insert(pid, FakeWorkload { exit_code: code });
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state.lock().unwrap()
    }

    fn identity_locked(state: &FakeState, pid: u32) -> Option<ProcessIdentity> {
        state
            .processes
            .get(&pid)
            .filter(|process| process.alive)
            .map(|process| process.identity.clone())
    }
}

impl Default for FakeBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl ResourceDomainBackend for FakeBackend {
    fn capabilities(&self) -> BackendCapabilities {
        self.lock().capabilities.clone()
    }

    fn create_domain(&self, req: &CreateDomainRequest) -> Result<DomainId, PlatformError> {
        let id = DomainId(match &req.parent {
            Some(parent) => format!("{}/{}", parent.as_str().trim_end_matches('/'), req.name),
            None => format!("/{}", req.name),
        });
        self.add_domain(id.clone(), req.limits.clone(), 0);
        Ok(id)
    }

    fn apply_limits(
        &self,
        domain: &DomainId,
        limits: &DomainLimits,
    ) -> Result<EffectiveLimits, PlatformError> {
        let mut state = self.lock();
        let fake = state
            .domains
            .get_mut(domain)
            .ok_or_else(|| PlatformError::Other(format!("unknown domain {}", domain.as_str())))?;
        fake.limits = limits.clone();
        Ok(EffectiveLimits {
            requested: limits.clone(),
            effective: limits.clone(),
            bound_by: None,
        })
    }

    fn usage(&self, domain: &DomainId) -> Result<DomainUsage, PlatformError> {
        let state = self.lock();
        let fake = state
            .domains
            .get(domain)
            .ok_or_else(|| PlatformError::Other(format!("unknown domain {}", domain.as_str())))?;
        Ok(DomainUsage {
            memory_current_bytes: if fake.unavailable.contains(&PressureField::Usage) {
                Metric::Unavailable
            } else {
                Metric::Value(fake.current)
            },
            cpu_usec: Metric::Value(0),
            pids_current: Metric::Value(0),
            populated: Metric::Value(fake.populated),
            memory_events: if fake.unavailable.contains(&PressureField::Events) {
                None
            } else {
                Some(MemoryEvents {
                    max: fake.events.1,
                    oom: fake.events.2,
                    oom_kill: fake.events.3,
                    oom_group_kill: 0,
                    memory_max: fake.limits.memory_max_bytes,
                })
            },
        })
    }

    fn admission_snapshot(
        &self,
        domains: &[DomainId],
    ) -> Result<Vec<AdmissionDomainSnapshot>, PlatformError> {
        let state = self.lock();
        let host = state.host_memory;
        let mut snapshots = Vec::new();
        let ids: Vec<DomainId> = if domains.is_empty() {
            state.domains.keys().cloned().collect()
        } else {
            domains.to_vec()
        };
        for id in &ids {
            match state.domains.get(id) {
                Some(fake) => {
                    let current = if fake.unavailable.contains(&PressureField::Usage) {
                        Metric::Unavailable
                    } else {
                        Metric::Value(fake.current)
                    };
                    let a_bytes = match (fake.limits.memory_max_bytes, current) {
                        (Some(limit), Metric::Value(current)) => {
                            Metric::Value(i128::from(limit) - i128::from(current))
                        }
                        _ => Metric::Unavailable,
                    };
                    snapshots.push(AdmissionDomainSnapshot {
                        domain: id.clone(),
                        control: MemoryControl::Max,
                        limit_bytes: fake.limits.memory_max_bytes,
                        current_bytes: current,
                        a_bytes,
                    });
                }
                None => snapshots.push(AdmissionDomainSnapshot {
                    domain: id.clone(),
                    control: MemoryControl::Max,
                    limit_bytes: None,
                    current_bytes: Metric::Unavailable,
                    a_bytes: Metric::Unavailable,
                }),
            }
        }
        snapshots.push(AdmissionDomainSnapshot {
            domain: DomainId("/".to_owned()),
            control: MemoryControl::Max,
            limit_bytes: None,
            current_bytes: Metric::Value(host.total.saturating_sub(host.available)),
            a_bytes: Metric::Value(i128::from(host.available)),
        });
        Ok(snapshots)
    }

    fn host_memory(&self) -> Result<HostMemory, PlatformError> {
        Ok(self.lock().host_memory)
    }

    fn pressure(&self, _kind: PressureKind) -> Result<Metric<Psi>, PlatformError> {
        Ok(self.lock().host_psi)
    }

    fn pressure_sample(&self, domain: &DomainId) -> Result<DomainPressureSample, PlatformError> {
        let state = self.lock();
        let fake = state
            .domains
            .get(domain)
            .ok_or_else(|| PlatformError::Other(format!("unknown domain {}", domain.as_str())))?;
        let metric = |field: PressureField, value: u64| {
            if fake.unavailable.contains(&field) {
                Metric::Unavailable
            } else {
                Metric::Value(value)
            }
        };
        let effective_limit = if fake.unavailable.contains(&PressureField::Limit) {
            Metric::Unavailable
        } else {
            match (fake.limits.memory_max_bytes, fake.limits.memory_high_bytes) {
                (Some(max), Some(high)) => Metric::Value(max.min(high)),
                (Some(max), None) | (None, Some(max)) => Metric::Value(max),
                (None, None) => Metric::Value(u64::MAX),
            }
        };
        Ok(DomainPressureSample {
            domain: domain.clone(),
            memory_current_bytes: metric(PressureField::Usage, fake.current),
            effective_limit_bytes: effective_limit,
            events_high: metric(PressureField::Events, fake.events.0),
            events_max: metric(PressureField::Events, fake.events.1),
            events_oom: metric(PressureField::Events, fake.events.2),
            events_oom_kill: metric(PressureField::Events, fake.events.3),
            psi_memory: if fake.unavailable.contains(&PressureField::Psi) {
                Metric::Unavailable
            } else {
                Metric::Value(Psi::default())
            },
        })
    }

    fn reclaim(&self, domain: &DomainId, bytes: u64) -> Result<Metric<u64>, PlatformError> {
        let mut state = self.lock();
        let fake = state
            .domains
            .get_mut(domain)
            .ok_or_else(|| PlatformError::Other(format!("unknown domain {}", domain.as_str())))?;
        if fake.unavailable.contains(&PressureField::Reclaim) {
            return Ok(Metric::Unavailable);
        }
        let freed = bytes.min(fake.current);
        fake.current -= freed;
        Ok(Metric::Value(freed))
    }

    fn freeze(&self, domain: &DomainId, frozen: bool) -> Result<(), PlatformError> {
        let mut state = self.lock();
        let fake = state
            .domains
            .get_mut(domain)
            .ok_or_else(|| PlatformError::Other(format!("unknown domain {}", domain.as_str())))?;
        fake.frozen = frozen;
        Ok(())
    }

    fn kill_tree(&self, domain: &DomainId) -> Result<KillOutcome, PlatformError> {
        let mut state = self.lock();
        let fake = state
            .domains
            .get_mut(domain)
            .ok_or_else(|| PlatformError::Other(format!("unknown domain {}", domain.as_str())))?;
        fake.populated = false;
        Ok(KillOutcome {
            descendants_left: 0,
        })
    }

    fn is_populated(&self, domain: &DomainId) -> Result<Metric<bool>, PlatformError> {
        let state = self.lock();
        Ok(match state.domains.get(domain) {
            Some(fake) => Metric::Value(fake.populated),
            None => Metric::Unavailable,
        })
    }

    fn remove_domain(&self, domain: &DomainId) -> Result<(), PlatformError> {
        let mut state = self.lock();
        match state.domains.get(domain) {
            Some(fake) if fake.populated => {
                Err(PlatformError::Other("domain is populated".to_owned()))
            }
            Some(_) => {
                state.domains.remove(domain);
                Ok(())
            }
            None => Err(PlatformError::Other(format!(
                "unknown domain {}",
                domain.as_str()
            ))),
        }
    }

    fn manager_domain(&self) -> Result<Option<DomainId>, PlatformError> {
        Ok(self
            .lock()
            .domains
            .keys()
            .next()
            .cloned()
            .or(Some(DomainId("/fake.slice".to_owned()))))
    }
}

impl ProcessCatalog for FakeBackend {
    fn boot_id(&self) -> Result<String, PlatformError> {
        Ok("fake-boot-id".to_owned())
    }

    fn identity(&self, pid: u32) -> Result<Option<ProcessIdentity>, PlatformError> {
        Ok(Self::identity_locked(&self.lock(), pid))
    }

    fn is_same_process(&self, id: &ProcessIdentity) -> Result<bool, PlatformError> {
        Ok(match Self::identity_locked(&self.lock(), id.pid) {
            Some(current) => current.start_token == id.start_token && current.boot_id == id.boot_id,
            None => false,
        })
    }

    fn descendants(&self, root_pid: u32) -> Result<Vec<ProcessIdentity>, PlatformError> {
        let state = self.lock();
        let mut out = Vec::new();
        for process in state.processes.values() {
            if !process.alive {
                continue;
            }
            let mut current = Some(process.identity.pid);
            let mut seen = BTreeSet::new();
            while let Some(pid) = current {
                if pid == root_pid {
                    out.push(process.identity.clone());
                    break;
                }
                if !seen.insert(pid) {
                    break;
                }
                current = state.processes.get(&pid).and_then(|p| p.parent);
            }
        }
        Ok(out)
    }

    fn domain_pids(&self, domain: &DomainId) -> Result<Vec<u32>, PlatformError> {
        let state = self.lock();
        Ok(state
            .processes
            .values()
            .filter(|p| {
                p.alive
                    && p.identity
                        .domain_rel
                        .as_deref()
                        .is_some_and(|rel| rel == domain.as_str())
            })
            .map(|p| p.identity.pid)
            .collect())
    }

    fn signal_process(
        &self,
        id: &ProcessIdentity,
        sig: ProcessSignal,
    ) -> Result<(), PlatformError> {
        if !self.is_same_process(id)? {
            return Err(PlatformError::Other("process identity mismatch".to_owned()));
        }
        if sig == ProcessSignal::Kill {
            self.set_process_alive(id.pid, false);
        }
        Ok(())
    }
}

impl PlacementProber for FakeBackend {
    fn probe(&self, ctx: &PlacementContext) -> Result<PlacementPlan, Vec<Diagnostic>> {
        let state = self.lock();
        if let Some(plan) = &state.placement_plan {
            return Ok(plan.clone());
        }
        if matches!(ctx.requested, Some(PlacementKind::Nested)) {
            return Err(vec![Diagnostic {
                code: "not_delegated".to_owned(),
            }]);
        }
        let kind = ctx.requested.unwrap_or(PlacementKind::Standalone);
        let accounting = Self::identity_locked(&state, ctx.pid)
            .and_then(|identity| identity.domain_rel)
            .map(DomainId)
            .or_else(|| Some(DomainId("/fake.slice".to_owned())));
        Ok(PlacementPlan {
            kind,
            host_domain: Some(DomainId("/fake.slice".to_owned())),
            control_boundary: (kind == PlacementKind::Standalone)
                .then(|| DomainId("/fake.slice".to_owned())),
            admission_domains: state.domains.keys().cloned().collect(),
            accounting_domain: accounting,
            host_oom_policy: None,
            fingerprint: None,
            forced_in_place_exec: ctx.tracks_pid,
            accepts_vivarium_kill: ctx.accepts_vivarium_kill,
            accepts_scope_termination: ctx.accepts_scope_termination,
            probe_pid: ctx.pid,
            probe_requested: ctx.requested,
            probe_tracks_pid: ctx.tracks_pid,
            probe_allow_parent_limit_escape: ctx.allow_parent_limit_escape,
            probe_delegated_roots: ctx.delegated_roots.clone(),
        })
    }

    fn prepare(
        &self,
        plan: &PlacementPlan,
        limits: &DomainLimits,
    ) -> Result<PreparedPlacement, Vec<Diagnostic>> {
        if plan.kind == PlacementKind::Nested
            && limits.memory_max_bytes.is_some()
            && !(plan.accepts_vivarium_kill && plan.accepts_scope_termination)
        {
            return Err(vec![Diagnostic {
                code: "hard_limit_not_accepted".to_owned(),
            }]);
        }
        if plan.kind == PlacementKind::Adopt {
            return Err(vec![Diagnostic {
                code: "adopt_prepare_refused".to_owned(),
            }]);
        }
        let domain = plan
            .accounting_domain
            .clone()
            .or_else(|| plan.control_boundary.clone())
            .ok_or_else(|| {
                vec![Diagnostic {
                    code: "no_domain".to_owned(),
                }]
            })?;
        if !self.lock().domains.contains_key(&domain) {
            return Err(vec![Diagnostic {
                code: "invalid_domain".to_owned(),
            }]);
        }
        if *limits != DomainLimits::default() {
            let _ = self.apply_limits(&domain, limits);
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

impl TerminalBackend for FakeBackend {
    fn create_session(
        &self,
        req: &CreateTerminalRequest,
    ) -> Result<TerminalSessionId, PlatformError> {
        if !req.env.is_empty() {
            return Err(PlatformError::Unavailable(
                "terminal session env is not supported by this backend".to_owned(),
            ));
        }
        let pid = {
            let mut state = self.lock();
            let pid = state.next_pid;
            state.next_pid += 1;
            pid
        };
        self.add_fake_process(pid);
        let session = TerminalSessionId(format!("fake-term-{pid}"));
        self.lock().terminals.insert(session.clone(), pid);
        let _ = req;
        Ok(session)
    }

    fn capture(&self, session: &TerminalSessionId, _lines: usize) -> Result<String, PlatformError> {
        let state = self.lock();
        match state.terminals.get(session) {
            Some(_) => Ok("fake terminal output\n".to_owned()),
            None => Err(PlatformError::Other("unknown terminal session".to_owned())),
        }
    }

    fn session_identity(
        &self,
        session: &TerminalSessionId,
    ) -> Result<Option<ProcessIdentity>, PlatformError> {
        let pid = self.lock().terminals.get(session).copied();
        match pid {
            Some(pid) => self.identity(pid),
            None => Ok(None),
        }
    }

    fn session_alive(&self, session: &TerminalSessionId) -> bool {
        let pid = self.lock().terminals.get(session).copied();
        pid.is_some_and(|pid| self.identity(pid).is_ok_and(|id| id.is_some()))
    }

    fn destroy_session(&self, session: &TerminalSessionId) -> Result<(), PlatformError> {
        let pid = self.lock().terminals.remove(session);
        if let Some(pid) = pid {
            self.set_process_alive(pid, false);
        }
        Ok(())
    }
}

impl LaunchBackend for FakeBackend {
    fn spawn(&self, req: &SpawnRequest) -> Result<LaunchedWorkload, PlatformError> {
        if matches!(req.kind, LaunchKind::Terminal) && !req.env.is_empty() {
            return Err(PlatformError::Unavailable(
                "terminal session env is not supported by this backend".to_owned(),
            ));
        }
        if matches!(req.kind, LaunchKind::DaemonSpawn) && !req.owner_nonce_hex.is_empty() {
            return Err(PlatformError::Unavailable(
                "daemon spawn does not accept an owner nonce".to_owned(),
            ));
        }
        match req.kind {
            LaunchKind::Terminal | LaunchKind::DaemonSpawn => {
                let pid = {
                    let mut state = self.lock();
                    let pid = state.next_pid;
                    state.next_pid += 1;
                    state.workloads.insert(
                        pid,
                        FakeWorkload {
                            exit_code: Metric::Unavailable,
                        },
                    );
                    pid
                };
                let identity = self.add_fake_process(pid);
                Ok(LaunchedWorkload {
                    identity,
                    domain: req.domain.clone(),
                })
            }
            LaunchKind::InPlaceExec => Err(PlatformError::Unavailable(
                "in-place exec is exec_in_place, not spawn".to_owned(),
            )),
            LaunchKind::None => Err(PlatformError::Unavailable(
                "launch kind none spawns nothing".to_owned(),
            )),
        }
    }

    fn exec_in_place(&self, req: &SpawnRequest) -> Result<(), PlatformError> {
        if req.kind != LaunchKind::InPlaceExec {
            return Err(PlatformError::Other(format!(
                "exec_in_place requires InPlaceExec kind, got {:?}",
                req.kind
            )));
        }
        // The fake cannot replace the test process image; it records
        // the intent deterministically instead of exec'ing.
        self.lock().exec_intents.push(req.clone());
        Ok(())
    }

    fn exited(&self, workload: &LaunchedWorkload) -> Result<bool, PlatformError> {
        Ok(self.identity(workload.identity.pid)?.is_none())
    }

    fn exit_code(&self, workload: &LaunchedWorkload) -> Metric<i32> {
        self.lock()
            .workloads
            .get(&workload.identity.pid)
            .map_or(Metric::Unavailable, |w| w.exit_code)
    }
}

impl PlatformBackend for FakeBackend {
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

/// Core `Platform` view of the fake for contract tests: host/admission
/// reads are real over the fake state; record-shaped control is
/// explicitly unavailable (the Linux adapter provides those).
impl Platform for CorePlatformAdapter<FakeBackend> {
    fn capabilities(&self) -> Capabilities {
        self.backend().resources().capabilities().core
    }

    fn host_memory(&self) -> Result<HostMemory, PlatformError> {
        self.backend().resources().host_memory()
    }

    fn admission_domains(
        &self,
    ) -> Result<Vec<vivarium_core::admission::AdmissionDomainSnapshot>, PlatformError> {
        trait_snapshots(self.backend())
    }

    fn admission_cgroup_limits(
        &self,
    ) -> Result<Vec<vivarium_core::admission::CgroupMemoryLimit>, PlatformError> {
        trait_cgroup_limits(self.backend())
    }

    fn host_psi(&self, resource: PsiResource) -> Result<Metric<Psi>, PlatformError> {
        let kind = match resource {
            PsiResource::Memory => PressureKind::Memory,
            PsiResource::Cpu => PressureKind::Cpu,
            PsiResource::Io => PressureKind::Io,
        };
        self.backend().resources().pressure(kind)
    }

    fn create_agent_scope(&self, agent: &AgentId, limits: &Limits) -> Result<(), PlatformError> {
        let _ = agent;
        let _ = limits;
        Ok(())
    }

    fn usage(&self, _agent: &AgentId) -> Result<vivarium_core::CgroupUsage, PlatformError> {
        Err(PlatformError::Unavailable(
            "fake backend has no record-shaped usage".to_owned(),
        ))
    }

    fn pressure_controls(&self, _agent: &AgentId) -> Result<PressureControls, PlatformError> {
        Err(PlatformError::Unavailable(
            "fake backend has no pressure controls".to_owned(),
        ))
    }

    fn set_limits(
        &self,
        _expected: &OwnershipRecord,
        _limits: &Limits,
    ) -> Result<(), PlatformError> {
        Err(PlatformError::Unavailable(
            "fake backend has no record control".to_owned(),
        ))
    }

    fn reclaim(&self, _expected: &OwnershipRecord, _bytes: u64) -> Result<u64, PlatformError> {
        Err(PlatformError::Unavailable(
            "fake backend has no record control".to_owned(),
        ))
    }

    fn freeze_children(
        &self,
        _expected: &OwnershipRecord,
        _frozen: bool,
    ) -> Result<(), PlatformError> {
        Err(PlatformError::Unavailable(
            "fake backend has no record control".to_owned(),
        ))
    }

    fn terminate_if(
        &self,
        _expected: &OwnershipRecord,
        _grace: Duration,
        _authorize: Option<&mut dyn FnMut() -> Result<bool, PlatformError>>,
    ) -> Result<Option<usize>, PlatformError> {
        Err(PlatformError::Unavailable(
            "fake backend has no record control".to_owned(),
        ))
    }
}
