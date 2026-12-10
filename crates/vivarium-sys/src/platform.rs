use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use vivarium_core::{AgentId, Capabilities, Metric, OwnershipRecord, PlatformError};

use crate::ownership::{self, refused, OrphanReport, Slot};
use crate::procfs::{self, Evidence};
use crate::{
    atomic_write, cgroup, doctor, io_error, lock, other, private_dir, random_hex, tmux,
    unavailable, validate_id,
};

type Members = BTreeMap<u32, Evidence>;

mod control;
mod launch;
mod runtime;

use runtime::{
    build_branch, kill_tasks, load_owned, mint_generation, observe,
    process_usage, recheck, scope_of, settle, signal_children, thaw_for_stop, wait_runtime,
};

/// Linux host integration. The runtime directory is kept across daemon restarts.
pub struct LinuxBackend {
    state: PathBuf,
    namespace: String,
    executable: PathBuf,
    capabilities: Capabilities,
    manager_group: Option<PathBuf>,
    records: Mutex<BTreeMap<AgentId, OwnershipRecord>>,
    /// Configured Vivarium slice unit name (D93); threaded to every
    /// scope/admission call. Never read from the environment.
    slice: String,
}

impl LinuxBackend {
    /// Use an owned, private runtime directory with a short absolute path. A
    /// missing directory is created with mode 0700 if its parent exists.
    pub fn new(state_dir: impl AsRef<Path>) -> Result<Self, PlatformError> {
        let executable =
            env::current_exe().map_err(|e| io_error(Path::new("/proc/self/exe"), e))?;
        Self::with_pane_executable(state_dir, executable)
    }

    /// Like [`Self::new`] with an explicit slice name (D93).
    pub fn new_with_slice(
        state_dir: impl AsRef<Path>,
        slice: impl Into<String>,
    ) -> Result<Self, PlatformError> {
        let executable =
            env::current_exe().map_err(|e| io_error(Path::new("/proc/self/exe"), e))?;
        Self::with_pane_executable_and_slice(state_dir, executable, slice)
    }

    /// The configured slice unit name.
    pub fn slice_name(&self) -> &str {
        &self.slice
    }

    /// Use a different executable that dispatches to [crate::pane_entrypoint].
    pub fn with_pane_executable(
        state_dir: impl AsRef<Path>,
        executable: impl AsRef<Path>,
    ) -> Result<Self, PlatformError> {
        Self::with_pane_executable_and_slice(state_dir, executable, cgroup::VIVARIUM_SLICE)
    }

    /// [`Self::with_pane_executable`] with an explicit slice name (D93).
    pub fn with_pane_executable_and_slice(
        state_dir: impl AsRef<Path>,
        executable: impl AsRef<Path>,
        slice: impl Into<String>,
    ) -> Result<Self, PlatformError> {
        let slice = slice.into();
        if !vivarium_core::config::valid_slice_name(&slice) {
            return Err(other(format!("invalid slice name {slice:?}")));
        }
        let state = private_dir(state_dir.as_ref(), true)?;
        let executable =
            fs::canonicalize(executable.as_ref()).map_err(|e| io_error(executable.as_ref(), e))?;
        let _guard = lock(&state.join("platform.lock"))?;
        let path = state.join("namespace");
        let namespace = match fs::read_to_string(&path) {
            Ok(namespace)
                if namespace.len() == 32
                    && namespace.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
            {
                namespace
            }
            Ok(_) => return Err(other("invalid Vivarium runtime namespace")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let namespace = random_hex()?;
                atomic_write(&path, namespace.as_bytes())?;
                namespace
            }
            Err(e) => return Err(io_error(&path, e)),
        };
        let (capabilities, manager_group) = doctor::detect_with_group();
        Ok(Self {
            state,
            namespace,
            executable,
            capabilities,
            manager_group,
            records: Mutex::new(BTreeMap::new()),
            slice,
        })
    }

    /// Disable cgroup operations and report the resulting capabilities.
    pub fn with_process_group_fallback(mut self) -> Self {
        self.capabilities = doctor::fallback(self.capabilities);
        self
    }

    /// The v0.1 core capability flags detected at construction.
    pub(crate) fn core_capabilities(&self) -> Capabilities {
        self.capabilities.clone()
    }

    /// The frozen §2.13 capability report derived from the same flags.
    pub(crate) fn platform_capabilities(
        &self,
    ) -> vivarium_core::runtime_model::PlatformCapabilities {
        use vivarium_core::runtime_model::{
            CapabilityStatus, PlatformCapabilities, PlatformCapability as Cap,
        };
        let caps = &self.capabilities;
        let status = |on: bool| {
            if on {
                CapabilityStatus::Supported
            } else {
                CapabilityStatus::Unsupported
            }
        };
        PlatformCapabilities::new()
            .with(Cap::HardMemoryLimit, status(caps.delegated_memory))
            .with(Cap::SoftMemoryLimit, status(caps.delegated_memory))
            .with(Cap::MemoryReclaim, status(caps.memory_reclaim))
            .with(Cap::CpuLimit, status(caps.delegated_cpu))
            .with(Cap::Freeze, status(caps.cgroup_freeze))
            .with(Cap::KillTree, status(caps.cgroup_kill))
            .with(
                Cap::DomainPressure,
                status(caps.psi && caps.delegated_memory),
            )
            .with(Cap::HostPressure, status(caps.psi))
            .with(Cap::DelegatedNesting, status(caps.delegated_memory))
            .with(Cap::ProcessStartIdentity, CapabilityStatus::Supported)
            .with(Cap::ExitNotification, CapabilityStatus::Supported)
    }

    pub(crate) fn manager_group_path(&self) -> Option<PathBuf> {
        self.manager_group.clone()
    }

    /// Locate a live slot by its tmux session name (backend trait path).
    pub(crate) fn find_slot_by_session(
        &self,
        session: &str,
    ) -> Result<(PathBuf, Slot), PlatformError> {
        for entry in fs::read_dir(&self.state).map_err(|e| io_error(&self.state, e))? {
            let entry = entry.map_err(|e| io_error(&self.state, e))?;
            let Ok(slot) = ownership::load(&entry.path()) else {
                continue;
            };
            if slot.record.tmux_session == session {
                return Ok((entry.path(), slot));
            }
        }
        Err(other(format!("no slot for terminal session {session}")))
    }

    /// Locate a slot by its recorded pane root pid (backend trait path).
    pub(crate) fn find_slot_by_root_pid(&self, pid: u32) -> Result<(PathBuf, Slot), PlatformError> {
        for entry in fs::read_dir(&self.state).map_err(|e| io_error(&self.state, e))? {
            let entry = entry.map_err(|e| io_error(&self.state, e))?;
            let Ok(slot) = ownership::load(&entry.path()) else {
                continue;
            };
            if slot.record.root_pid == pid {
                return Ok((entry.path(), slot));
            }
        }
        Err(other(format!("no slot for root pid {pid}")))
    }

    /// Supply the daemon's persisted SQLite record. Control checks it again
    /// against the runtime launch evidence, tmux and procfs on every operation.
    pub fn register_ownership(&self, record: OwnershipRecord) -> Result<(), PlatformError> {
        validate_id(&record.agent)?;
        self.records
            .lock()
            .map_err(other)?
            .insert(record.agent.clone(), record);
        Ok(())
    }

    /// Register only the run still occupying the slot under the platform lock.
    pub fn register_current_ownership(
        &self,
        record: &OwnershipRecord,
    ) -> Result<(), PlatformError> {
        let _guard = self.lock(&record.agent)?;
        let dir = self.slot_dir(&record.agent)?;
        let slot = load_owned(&dir, &record.agent)?;
        ownership::record_matches(&dir, &slot, record)?;
        self.register_ownership(record.clone())
    }

    pub fn forget_ownership(&self, agent: &AgentId) -> Result<(), PlatformError> {
        self.records.lock().map_err(other)?.remove(agent);
        Ok(())
    }

    pub fn check_ownership(&self, record: &OwnershipRecord) -> Result<(), PlatformError> {
        let dir = self.slot_dir(&record.agent)?;
        let slot = load_owned(&dir, &record.agent)?;
        ownership::verify_terminal_leg(&dir, &slot, record).map(|_| ())
    }



    pub fn audit(&self, records: &[OwnershipRecord]) -> Result<OrphanReport, PlatformError> {
        let mut report = OrphanReport::default();
        let mut registered_members = BTreeMap::new();
        let ids: BTreeSet<_> = records.iter().map(|record| &record.agent).collect();
        for record in records {
            if !ownership::root_live(record)? {
                report.rows_without_process.push(record.agent.clone());
            }
            let verified = (|| {
                let dir = self.slot_dir(&record.agent)?;
                let slot = load_owned(&dir, &record.agent)?;
                ownership::verify_terminal_leg(&dir, &slot, record)
            })();
            match verified {
                Ok(members) => {
                    report.recovered.push(record.agent.clone());
                    registered_members.insert((&record.agent.0, &record.owner_token), members);
                }
                Err(err) => {
                    report
                        .mismatches
                        .insert(record.agent.clone(), err.to_string());
                }
            }
        }
        for entry in fs::read_dir(&self.state).map_err(|e| io_error(&self.state, e))? {
            let entry = entry.map_err(|e| io_error(&self.state, e))?;
            let name = entry.file_name();
            let Some(id) = name.to_str().and_then(|name| name.strip_prefix("agent-")) else {
                continue;
            };
            if !entry
                .file_type()
                .map_err(|e| io_error(&entry.path(), e))?
                .is_dir()
            {
                continue;
            }
            let agent = AgentId(id.to_owned());
            if ids.contains(&agent) {
                continue;
            }
            let members = match ownership::load(&entry.path()) {
                Ok(slot) => ownership::live_members(&slot)?,
                Err(PlatformError::Io { source, .. })
                    if source.kind() == io::ErrorKind::NotFound =>
                {
                    Vec::new()
                }
                Err(err) => return Err(err),
            };
            if !members.is_empty() {
                report.unregistered_slots.insert(agent, members);
            }
        }
        let prefix = format!("{}-", self.namespace);
        report.token_orphans = ownership::token_processes(&prefix, false)?
            .into_iter()
            .filter(|(pid, agent, token)| {
                !registered_members
                    .get(&(agent, token))
                    .is_some_and(|members| members.contains_key(pid))
            })
            .map(|(pid, _, _)| pid)
            .collect();
        Ok(report)
    }

    pub fn capture_pane(
        &self,
        record: &OwnershipRecord,
        lines: usize,
    ) -> Result<String, PlatformError> {
        let dir = self.slot_dir(&record.agent)?;
        let slot = load_owned(&dir, &record.agent)?;
        ownership::record_matches(&dir, &slot, record)?;
        let output = tmux::capture(&dir, &slot.pane_id, lines.max(1))?;
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Remove a stale socket after read-only evidence confirms the agent exited.
    /// Keep the launch receipt so exit status and orphan checks remain available.
    pub fn release_exited(&self, record: &OwnershipRecord) -> Result<(), PlatformError> {
        let _guard = self.lock(&record.agent)?;
        let dir = self.slot_dir(&record.agent)?;
        let slot = load_owned(&dir, &record.agent)?;
        if !ownership::agent_exited(&dir, &slot, record)? {
            return Err(refused(&record.agent, "agent still has live processes"));
        }
        wait_runtime(&dir, &slot)
    }

    pub fn clear_cpu_max(&self, expected: &OwnershipRecord) -> Result<(), PlatformError> {
        self.control_group(expected, |group| {
            let path = group.join("cpu.max");
            let text = cgroup::read(&path)?;
            let period = text
                .split_whitespace()
                .nth(1)
                .ok_or_else(|| unavailable("cpu.max period"))?;
            let expected = format!("max {period}");
            cgroup::write(&path, &expected, false)?;
            if cgroup::read(&path)?.trim() != expected {
                return Err(other("cpu.max read-back failed"));
            }
            Ok(())
        })
    }

    pub fn set_io_weight(
        &self,
        expected: &OwnershipRecord,
        weight: Option<u32>,
    ) -> Result<(), PlatformError> {
        self.control_group(expected, |group| {
            let weight = weight.unwrap_or(100);
            if !(1..=10_000).contains(&weight) {
                return Err(other("I/O weight must be between 1 and 10000"));
            }
            let path = group.join("io.weight");
            let expected = format!("default {weight}");
            cgroup::write(&path, &expected, false)?;
            if !cgroup::read(&path)?.lines().any(|line| line == expected) {
                return Err(other("io.weight read-back failed"));
            }
            Ok(())
        })
    }

    /// Lightweight, read-only accounting for admission between monitor samples.
    /// Validate the receipt, pane identity and pinned cgroup before crediting bytes.
    pub fn admission_usage(&self, record: &OwnershipRecord) -> Result<Metric<u64>, PlatformError> {
        let dir = self.slot_dir(&record.agent)?;
        let slot = load_owned(&dir, &record.agent)?;
        ownership::record_matches(&dir, &slot, record)?;
        if slot.boot_id != ownership::boot_id()? || !ownership::root_live(record)? {
            return Ok(Metric::Unavailable);
        }
        let Some(scope) = slot.scope else {
            return Ok(Metric::Unavailable);
        };
        let group = cgroup::Dir::open(
            &scope.agent_group(),
            scope.agent_inode.unwrap_or(scope.inode),
        )?;
        Ok(Metric::Value(cgroup::number_required(
            &group.path().join("memory.current"),
        )?))
    }

    pub fn swap_room(&self, agent: &AgentId) -> Metric<u64> {
        let room = || -> Option<u64> {
            let dir = self.slot_dir(agent).ok()?;
            let scope = ownership::load(&dir).ok()?.scope?;
            let mut room = procfs::host_memory().ok()?.swap_free;
            for group in scope
                .group
                .ancestors()
                .take_while(|path| *path != Path::new(cgroup::MOUNT))
            {
                let max = fs::read_to_string(group.join("memory.swap.max")).ok()?;
                if max.trim() != "max" {
                    let max: u64 = max.trim().parse().ok()?;
                    let used = fs::read_to_string(group.join("memory.swap.current")).ok()?;
                    room = room.min(max.saturating_sub(used.trim().parse().ok()?));
                }
            }
            Some(room)
        };
        procfs::metric(room())
    }

}
