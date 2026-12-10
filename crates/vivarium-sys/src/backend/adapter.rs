//! Core `Platform` adapter over a sys backend (PLATFORM_BACKEND §3).
//!
//! The generic struct wraps any `PlatformBackend`. The v0.1
//! record/agent-shaped `Platform` methods delegate to the Linux
//! backend's inherent helpers (the former `impl Platform for
//! LinuxPlatform`, moved unchanged); the fake backend gets a subset
//! impl for contract tests (admission/host reads real, record
//! control explicitly unavailable).

use std::path::Path;
use std::time::Duration;

use vivarium_core::admission::{AdmissionDomainSnapshot, CgroupMemoryLimit};
use vivarium_core::{
    AgentId, Capabilities, CgroupUsage, HostMemory, Limits, MemoryEvents, Metric, OwnershipRecord,
    Platform, PlatformError, PressureControls, Psi, PsiResource,
};

use super::PlatformBackend;
use crate::ownership::OrphanReport;
use crate::platform::LinuxBackend;

pub struct CorePlatformAdapter<B> {
    backend: B,
}

impl<B> CorePlatformAdapter<B> {
    pub fn from_backend(backend: B) -> Self {
        Self { backend }
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn into_backend(self) -> B {
        self.backend
    }
}

/// Inherent Linux surface (launch, ownership registration, captures,
/// build cgroups): delegates 1:1 to the Linux backend, so existing
/// `LinuxPlatform` call sites (daemon CLI backend, sys tests) are
/// unchanged via the `LinuxPlatform` type alias in `lib.rs`.
impl CorePlatformAdapter<LinuxBackend> {
    pub fn new(state_dir: impl AsRef<Path>) -> Result<Self, PlatformError> {
        Ok(Self {
            backend: LinuxBackend::new(state_dir)?,
        })
    }

    pub fn with_pane_executable(
        state_dir: impl AsRef<Path>,
        executable: impl AsRef<Path>,
    ) -> Result<Self, PlatformError> {
        Ok(Self {
            backend: LinuxBackend::with_pane_executable(state_dir, executable)?,
        })
    }

    /// Like [`Self::new`] with an explicit slice name (D93).
    pub fn new_with_slice(
        state_dir: impl AsRef<Path>,
        slice: impl Into<String>,
    ) -> Result<Self, PlatformError> {
        Ok(Self {
            backend: LinuxBackend::new_with_slice(state_dir, slice)?,
        })
    }

    pub fn with_process_group_fallback(self) -> Self {
        Self {
            backend: self.backend.with_process_group_fallback(),
        }
    }

    pub fn register_ownership(&self, record: OwnershipRecord) -> Result<(), PlatformError> {
        self.backend.register_ownership(record)
    }

    pub fn register_current_ownership(
        &self,
        record: &OwnershipRecord,
    ) -> Result<(), PlatformError> {
        self.backend.register_current_ownership(record)
    }

    pub fn forget_ownership(&self, agent: &AgentId) -> Result<(), PlatformError> {
        self.backend.forget_ownership(agent)
    }

    pub fn check_ownership(&self, record: &OwnershipRecord) -> Result<(), PlatformError> {
        self.backend.check_ownership(record)
    }

    pub fn agent_exited(&self, record: &OwnershipRecord) -> Result<bool, PlatformError> {
        self.backend.agent_exited(record)
    }

    pub fn agent_exit_code(&self, record: &OwnershipRecord) -> Result<Metric<i32>, PlatformError> {
        self.backend.agent_exit_code(record)
    }

    pub fn launch_agent(
        &self,
        agent: &AgentId,
        worktree: &Path,
        argv: &[String],
        shim_dir: Option<&Path>,
        limits: &Limits,
    ) -> Result<OwnershipRecord, PlatformError> {
        self.backend
            .launch_agent(agent, worktree, argv, shim_dir, limits)
    }

    pub fn launch_agent_with_registration(
        &self,
        agent: &AgentId,
        worktree: &Path,
        argv: &[String],
        shim_dir: Option<&Path>,
        limits: &Limits,
        register: impl FnOnce(&OwnershipRecord) -> Result<(), PlatformError>,
    ) -> Result<OwnershipRecord, PlatformError> {
        self.backend
            .launch_agent_with_registration(agent, worktree, argv, shim_dir, limits, register)
    }

    pub fn audit(&self, records: &[OwnershipRecord]) -> Result<OrphanReport, PlatformError> {
        self.backend.audit(records)
    }

    pub fn capture_pane(
        &self,
        record: &OwnershipRecord,
        lines: usize,
    ) -> Result<String, PlatformError> {
        self.backend.capture_pane(record, lines)
    }

    pub fn release_exited(&self, record: &OwnershipRecord) -> Result<(), PlatformError> {
        self.backend.release_exited(record)
    }

    pub fn clear_cpu_max(&self, expected: &OwnershipRecord) -> Result<(), PlatformError> {
        self.backend.clear_cpu_max(expected)
    }

    pub fn set_io_weight(
        &self,
        expected: &OwnershipRecord,
        weight: Option<u32>,
    ) -> Result<(), PlatformError> {
        self.backend.set_io_weight(expected, weight)
    }

    pub fn admission_usage(&self, record: &OwnershipRecord) -> Result<Metric<u64>, PlatformError> {
        self.backend.admission_usage(record)
    }

    pub fn swap_room(&self, agent: &AgentId) -> Metric<u64> {
        self.backend.swap_room(agent)
    }

    pub fn prepare_build(
        &self,
        record: &OwnershipRecord,
        launcher_pid: u32,
    ) -> Result<Option<vivarium_core::gate::BuildCgroup>, PlatformError> {
        self.backend.prepare_build(record, launcher_pid)
    }

    pub fn build_usage(
        &self,
        build: &vivarium_core::gate::BuildCgroup,
    ) -> Result<vivarium_core::gate::BuildUsage, PlatformError> {
        self.backend.build_usage(build)
    }

    pub fn remove_build(
        &self,
        build: &vivarium_core::gate::BuildCgroup,
    ) -> Result<bool, PlatformError> {
        self.backend.remove_build(build)
    }
}

impl Platform for CorePlatformAdapter<LinuxBackend> {
    fn capabilities(&self) -> Capabilities {
        self.backend.core_capabilities()
    }

    fn host_memory(&self) -> Result<HostMemory, PlatformError> {
        self.backend.platform_host_memory()
    }

    fn admission_domains(&self) -> Result<Vec<AdmissionDomainSnapshot>, PlatformError> {
        Ok(self
            .backend
            .platform_admission_limits()?
            .iter()
            .map(AdmissionDomainSnapshot::from_cgroup_limit)
            .collect())
    }

    fn admission_cgroup_limits(&self) -> Result<Vec<CgroupMemoryLimit>, PlatformError> {
        // Legacy list re-implemented on top of the neutral snapshots.
        Ok(self
            .admission_domains()?
            .iter()
            .filter_map(AdmissionDomainSnapshot::to_cgroup_limit)
            .collect())
    }

    fn host_psi(&self, resource: PsiResource) -> Result<Metric<Psi>, PlatformError> {
        self.backend.platform_host_psi(resource)
    }

    fn create_agent_scope(&self, agent: &AgentId, limits: &Limits) -> Result<(), PlatformError> {
        self.backend.platform_create_agent_scope(agent, limits)
    }

    fn usage(&self, agent: &AgentId) -> Result<CgroupUsage, PlatformError> {
        self.backend.platform_usage(agent)
    }

    fn memory_events(&self, record: &OwnershipRecord) -> Option<MemoryEvents> {
        self.backend.platform_memory_events(record)
    }

    fn exited_normally(&self, record: &OwnershipRecord) -> Option<bool> {
        self.backend.platform_exited_normally(record)
    }

    fn never_started(&self, record: &OwnershipRecord) -> bool {
        self.backend.platform_never_started(record)
    }

    fn pressure_controls(&self, agent: &AgentId) -> Result<PressureControls, PlatformError> {
        self.backend.platform_pressure_controls(agent)
    }

    fn set_limits(&self, expected: &OwnershipRecord, limits: &Limits) -> Result<(), PlatformError> {
        self.backend.platform_set_limits(expected, limits)
    }

    fn reclaim(&self, expected: &OwnershipRecord, bytes: u64) -> Result<u64, PlatformError> {
        self.backend.platform_reclaim(expected, bytes)
    }

    fn freeze_children(
        &self,
        expected: &OwnershipRecord,
        frozen: bool,
    ) -> Result<(), PlatformError> {
        self.backend.platform_freeze_children(expected, frozen)
    }

    fn terminate_if(
        &self,
        expected: &OwnershipRecord,
        grace: Duration,
        authorize: Option<&mut dyn FnMut() -> Result<bool, PlatformError>>,
    ) -> Result<Option<usize>, PlatformError> {
        self.backend
            .platform_terminate_if(expected, grace, authorize)
    }
}

/// Generic snapshot bridge used by non-Linux backends' `Platform`
/// impls (the fake): trait snapshots converted to the core DTO.
pub fn trait_snapshots<B: PlatformBackend>(
    backend: &B,
) -> Result<Vec<AdmissionDomainSnapshot>, PlatformError> {
    Ok(backend
        .resources()
        .admission_snapshot(&[])?
        .iter()
        .map(AdmissionDomainSnapshot::from)
        .collect::<Vec<_>>())
}

/// Legacy conversion of backend snapshots (finite, measured only).
pub fn trait_cgroup_limits<B: PlatformBackend>(
    backend: &B,
) -> Result<Vec<CgroupMemoryLimit>, PlatformError> {
    Ok(trait_snapshots(backend)?
        .iter()
        .filter_map(AdmissionDomainSnapshot::to_cgroup_limit)
        .collect())
}
