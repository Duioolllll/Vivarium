use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs::{self, DirBuilder, File};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};
use vivarium_core::admission::CgroupMemoryLimit;
use vivarium_core::{
    AgentId, Capabilities, CgroupUsage, HostMemory, Limits, MemoryEvents, Metric, OwnershipRecord,
    PlatformError, PressureControls, Psi, PsiResource,
};

use crate::ownership::{self, refused, OrphanReport, Scope, Slot};
use crate::procfs::{self, Evidence, Process};
use crate::{
    atomic_write, cgroup, checked, doctor, io_error, lock, other, private_dir, random_hex, tmux,
    unavailable, validate_id, write_json,
};

type Members = BTreeMap<u32, Evidence>;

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

    pub fn agent_exited(&self, record: &OwnershipRecord) -> Result<bool, PlatformError> {
        let _guard = self.lock(&record.agent)?;
        self.agent_exited_locked(record)
    }

    fn agent_exited_locked(&self, record: &OwnershipRecord) -> Result<bool, PlatformError> {
        let dir = self.slot_dir(&record.agent)?;
        if matches!(fs::symlink_metadata(&dir), Err(err) if err.kind() == io::ErrorKind::NotFound) {
            return self.exited_without_slot(&dir, record);
        }
        let slot = load_owned(&dir, &record.agent)?;
        let exited = ownership::agent_exited(&dir, &slot, record)?;
        if exited {
            finish_failed_pane(&dir, &slot)?;
        }
        Ok(exited)
    }

    fn exited_without_slot(
        &self,
        dir: &Path,
        record: &OwnershipRecord,
    ) -> Result<bool, PlatformError> {
        // Older versions deleted receipts after bootstrap failure. A delegated
        // scope still provides independent evidence of any remaining processes.
        let suffix = Path::new(&self.slice)
            .join(tmux::unit(&record.agent))
            .join(cgroup::WORKLOAD);
        let scope = cgroup::absolute(&record.cgroup).and_then(|pane| {
            let depth = if pane.ends_with(suffix.join(cgroup::AGENT).join(cgroup::PANE)) {
                3
            } else if pane.ends_with(suffix.join(cgroup::PANE)) {
                2
            } else {
                return None;
            };
            pane.ancestors().nth(depth).map(Path::to_owned)
        });
        let Some(scope) = scope else {
            return Err(refused(
                &record.agent,
                "missing launch receipt and delegated scope",
            ));
        };
        if Path::new(&record.tmux_socket) != tmux::socket(dir)
            || !record
                .owner_token
                .starts_with(&format!("{}-", self.namespace))
        {
            return Err(refused(
                &record.agent,
                "missing launch receipt and matching runtime identity",
            ));
        }
        if ownership::root_live(record)?
            || !ownership::token_processes(&record.owner_token, true)?.is_empty()
        {
            return Ok(false);
        }
        match cgroup::populated(&scope) {
            Ok(populated) => Ok(!populated),
            Err(PlatformError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                Ok(true)
            }
            Err(err) => Err(err),
        }
    }

    /// Exit status if the pane observed the workload finish and reaped its
    /// children. This is the daemon recovery path (`Backend::exit_code`):
    /// a supervisor status file whose generation, boot_id and root
    /// pid/start-ticks match the DB record (via the slot receipt tied to
    /// it by `record_matches`) is consumed — read once and removed — and
    /// otherwise the v0.1 `exited` raw-status file is used unchanged.
    pub fn agent_exit_code(&self, record: &OwnershipRecord) -> Result<Metric<i32>, PlatformError> {
        let _guard = self.lock(&record.agent)?;
        if !self.agent_exited_locked(record)? {
            return Ok(Metric::Unavailable);
        }
        if let Some(status) = self.consume_supervisor_status(record) {
            return Ok(procfs::metric(status.metric()));
        }
        let status = self.exited_file_status(record);
        Ok(procfs::metric(status.and_then(|status| {
            if libc::WIFEXITED(status) {
                Some(libc::WEXITSTATUS(status))
            } else if libc::WIFSIGNALED(status) {
                Some(128 + libc::WTERMSIG(status))
            } else {
                None
            }
        })))
    }

    fn supervisor_identity(
        dir: &Path,
        slot: &Slot,
        record: &OwnershipRecord,
    ) -> crate::supervise::ExpectedIdentity {
        let started = crate::read_json::<tmux::Started>(&dir.join(tmux::STARTED)).ok();
        crate::supervise::ExpectedIdentity {
            generation: slot.generation,
            boot_id: slot.boot_id.clone(),
            root_pid: record.root_pid,
            root_start_ticks: record.root_start_ticks,
            workload_pid: started.as_ref().map(|s| s.pid),
            workload_start_ticks: started.and_then(|s| s.ticks),
        }
    }

    /// Peek (without consuming) a matched supervisor status. Used by
    /// `exited_normally`, which may run before `agent_exit_code` consumes
    /// the file. Ignored files produce a diagnostic and are never trusted.
    fn peek_supervisor_status(
        &self,
        record: &OwnershipRecord,
    ) -> Option<crate::supervise::SupervisorStatus> {
        let dir = self.slot_dir(&record.agent).ok()?;
        let slot = load_owned(&dir, &record.agent).ok()?;
        ownership::record_matches(&dir, &slot, record).ok()?;
        let expected = Self::supervisor_identity(&dir, &slot, record);
        match crate::supervise::read_status(&dir, &expected) {
            crate::supervise::StatusRead::Matched(status) => Some(*status),
            crate::supervise::StatusRead::Missing => None,
            crate::supervise::StatusRead::Ignored(diag) => {
                eprintln!(
                    "vivarium: supervisor status ignored for {}: {diag}",
                    record.agent
                );
                None
            }
        }
    }

    fn consume_supervisor_status(
        &self,
        record: &OwnershipRecord,
    ) -> Option<crate::supervise::SupervisorStatus> {
        let dir = self.slot_dir(&record.agent).ok()?;
        let slot = load_owned(&dir, &record.agent).ok()?;
        ownership::record_matches(&dir, &slot, record).ok()?;
        let expected = Self::supervisor_identity(&dir, &slot, record);
        match crate::supervise::consume_status(&dir, &expected) {
            crate::supervise::StatusRead::Matched(status) => Some(*status),
            crate::supervise::StatusRead::Missing => None,
            crate::supervise::StatusRead::Ignored(diag) => {
                eprintln!(
                    "vivarium: supervisor status ignored for {}: {diag}",
                    record.agent
                );
                None
            }
        }
    }

    fn exited_file_status(&self, record: &OwnershipRecord) -> Option<i32> {
        let dir = self.slot_dir(&record.agent).ok()?;
        let slot = load_owned(&dir, &record.agent).ok()?;
        ownership::record_matches(&dir, &slot, record).ok()?;
        fs::read_to_string(dir.join(tmux::EXITED))
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    fn workload_exit_status(&self, record: &OwnershipRecord) -> Option<i32> {
        // Peek only: consumption happens in agent_exit_code so an early
        // exited_normally cannot delete the sole copy before it is read.
        if let Some(status) = self.peek_supervisor_status(record) {
            return Some(status.raw_status);
        }
        self.exited_file_status(record)
    }

    /// Launch an agent in its worktree. Persist the returned record and pass
    /// it to [Self::register_ownership] before requesting control operations.
    pub fn launch_agent(
        &self,
        agent: &AgentId,
        worktree: &Path,
        argv: &[String],
        shim_dir: Option<&Path>,
        limits: &Limits,
    ) -> Result<OwnershipRecord, PlatformError> {
        self.launch_agent_with_registration(agent, worktree, argv, shim_dir, limits, |_| Ok(()))
    }

    /// Run a database registration callback with the validated record before
    /// releasing the pane. The callback runs under the per-agent runtime lock.
    /// It may use read-only checks such as `check_ownership` that do not acquire
    /// the lock.
    pub fn launch_agent_with_registration(
        &self,
        agent: &AgentId,
        worktree: &Path,
        argv: &[String],
        shim_dir: Option<&Path>,
        limits: &Limits,
        register: impl FnOnce(&OwnershipRecord) -> Result<(), PlatformError>,
    ) -> Result<OwnershipRecord, PlatformError> {
        let _guard = self.lock(agent)?;
        if argv.first().map_or(true, String::is_empty) {
            return Err(other("empty workload command"));
        }
        let worktree = fs::canonicalize(worktree).map_err(|e| io_error(worktree, e))?;
        if !worktree.is_dir() {
            return Err(other("the agent worktree is not a directory"));
        }
        let old_path = env::var_os("PATH").unwrap_or_default();
        let mut paths: Vec<_> = env::split_paths(&old_path).collect();
        if let Some(path) = shim_dir {
            let shim = fs::canonicalize(path).map_err(|e| io_error(path, e))?;
            if !shim.is_dir() {
                return Err(other("the shim path is not a directory"));
            }
            paths.insert(0, shim);
        }
        let path = PathBuf::from(env::join_paths(paths).map_err(other)?);
        let dir = self.slot_dir(agent)?;
        let mut slot = match self.load_slot(&dir, agent)? {
            Some(slot)
                if !dir
                    .join(tmux::GO)
                    .try_exists()
                    .map_err(|e| io_error(&dir, e))?
                    && ownership::root_live(&slot.record)? =>
            {
                slot
            }
            previous => self.prepare_slot(agent, &dir, previous, limits)?,
        };
        let setup = (|| {
            ownership::verify_terminal_leg(&dir, &slot, &slot.record)?;
            // Limits apply before the gate opens, including to pre-created slots.
            if let Some(scope) = &slot.scope {
                let group = cgroup::Dir::open(&scope.group, scope.inode)?;
                cgroup::apply_limits(&group.path(), limits)?;
            }
            tmux::set_path(&dir, &slot.record.tmux_session, &path)?;
            slot.record.worktree = worktree.clone();
            write_json(&dir.join(ownership::METADATA), &slot)
        })();
        if let Err(err) = setup {
            self.clear_unstarted(&dir, &slot);
            return Err(err);
        }
        let mut launch = tmux::Launch {
            pid: slot.record.root_pid,
            ticks: slot.record.root_start_ticks,
            group: slot.record.cgroup.clone(),
            workload: slot.scope.as_ref().map(|scope| {
                (
                    scope.agent_group(),
                    scope.agent_inode.unwrap_or(scope.inode),
                )
            }),
            limit_group: slot
                .scope
                .as_ref()
                .map(|scope| (scope.group.clone(), scope.inode)),
            worktree,
            argv: argv.to_owned(),
            path,
            session_bus: env::var("DBUS_SESSION_BUS_ADDRESS").ok(),
            generation: slot.generation,
            boot_id: slot.boot_id.clone(),
        };
        if let Err(err) = register(&slot.record) {
            self.clear_unstarted(&dir, &slot);
            return Err(err);
        }
        // The daemon may have handed over the persisted launch generation
        // (it writes GENERATION_HANDOFF into the slot dir inside the
        // registration callback). Adopt it so the supervisor status file's
        // generation matches the DB row, then remove the handoff file so a
        // later launch can never pick up a stale value.
        if let Ok(text) = fs::read_to_string(dir.join(crate::supervise::GENERATION_HANDOFF)) {
            let _ = fs::remove_file(dir.join(crate::supervise::GENERATION_HANDOFF));
            if let Ok(generation) = text.trim().parse::<u64>() {
                if generation != 0 && generation != slot.generation {
                    slot.generation = generation;
                    launch.generation = generation;
                    let _ = write_json(&dir.join(ownership::METADATA), &slot);
                }
            }
        }
        // Registration can block. Check again before releasing the gate.
        if let Err(err) = ownership::verify_terminal_leg(&dir, &slot, &slot.record) {
            self.clear_unstarted(&dir, &slot);
            return Err(err);
        }
        if let Err(err) = write_json(&dir.join(tmux::GO), &launch) {
            self.clear_unstarted(&dir, &slot);
            return Err(err);
        }
        let started = Instant::now();
        loop {
            if dir.join(tmux::STARTED).is_file() {
                return Ok(slot.record);
            }
            if let Ok(error) = fs::read_to_string(dir.join(tmux::BOOTSTRAP_ERROR)) {
                self.clear_unstarted(&dir, &slot);
                return Err(other(error));
            }
            if started.elapsed() > Duration::from_secs(5) {
                // Return the checked identity for supervision if exec is still
                // in progress. A slow exec must remain visible to the daemon.
                if ownership::root_live(&slot.record)? {
                    return Ok(slot.record);
                }
                // A workload can hit its limit before the pane writes STARTED.
                if self
                    .platform_memory_events(&slot.record)
                    .is_some_and(|events| events.oom_kill > 0 || events.oom_group_kill > 0)
                {
                    return Ok(slot.record);
                }
                return Err(other("pane exited before the workload started"));
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn clear_unstarted(&self, dir: &Path, slot: &Slot) {
        // A GO write can fail after the atomic rename. Only clean up a closed
        // gate or a pane that explicitly reported failure before spawn.
        if !ownership::never_started(dir).unwrap_or(false) {
            return;
        }
        if tmux::pane(dir, &slot.record.tmux_session).is_ok_and(|pane| {
            pane.server_pid == slot.server_pid
                && pane.pane_pid == slot.record.root_pid
                && pane.pane_id == slot.pane_id
                && pane.token == slot.record.owner_token
                && pane.agent == slot.record.agent.0
        }) && procfs::process(slot.server_pid)
            .is_ok_and(|p| p.is_some_and(|p| p.live() && p.start_ticks == slot.server_ticks))
        {
            tmux::kill_new_server(dir);
        }
        let _ = wait_runtime(dir, slot);
        // Retain the matching receipt so SQLite can release its reservation
        // once the pane and its processes are gone, including after a restart.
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

    fn prepare(&self, agent: &AgentId, dir: &Path, limits: &Limits) -> Result<Slot, PlatformError> {
        let previous = self.load_slot(dir, agent)?;
        self.prepare_slot(agent, dir, previous, limits)
    }

    fn load_slot(&self, dir: &Path, agent: &AgentId) -> Result<Option<Slot>, PlatformError> {
        match fs::symlink_metadata(dir) {
            Ok(_) => {
                private_dir(dir, false)?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_error(dir, e)),
        }
        match ownership::load(dir) {
            Ok(slot) => return Ok(Some(slot)),
            Err(PlatformError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(refused(agent, err)),
        }
        // The platform creates these private directories under its runtime
        // lock. A partial slot may be retried once no pane or server uses it.
        for name in [ownership::METADATA, tmux::GO, tmux::STARTED, tmux::EXITED] {
            match fs::symlink_metadata(dir.join(name)) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                _ => return Err(refused(agent, "incomplete slot has launch evidence")),
            }
        }
        let socket = tmux::socket(dir);
        if let Some(parent) = socket.parent() {
            match fs::symlink_metadata(parent) {
                Ok(_) => {
                    private_dir(parent, false)?;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(io_error(parent, e)),
            }
        }
        let prefix = format!("{}-", self.namespace);
        if !tmux::clear_dead_socket(dir)?
            || ownership::slot_preparing(agent, &prefix)?
            || ownership::token_processes(&prefix, false)?
                .iter()
                .any(|(_, id, _)| id == &agent.0)
        {
            return Err(refused(agent, "incomplete slot still has live processes"));
        }
        fs::remove_dir_all(dir).map_err(|e| io_error(dir, e))?;
        Ok(None)
    }

    fn prepare_slot(
        &self,
        agent: &AgentId,
        dir: &Path,
        previous: Option<Slot>,
        limits: &Limits,
    ) -> Result<Slot, PlatformError> {
        if let Some(previous) = previous {
            if !ownership::agent_exited(dir, &previous, &previous.record)? {
                return Err(other(format!("agent {agent} already has a runtime slot")));
            }
            wait_runtime(dir, &previous)?;
            fs::remove_dir_all(dir).map_err(|e| io_error(dir, e))?;
        }
        let socket = tmux::socket(dir);
        if socket.as_os_str().as_bytes().len() >= 108 {
            return Err(other(format!(
                "tmux socket path is too long: {}",
                socket.display()
            )));
        }
        let socket = socket
            .to_str()
            .ok_or_else(|| other("tmux socket path must be UTF-8"))?;
        DirBuilder::new()
            .mode(0o700)
            .create(dir)
            .map_err(|e| io_error(dir, e))?;
        let result = self.prepare_new(agent, dir, socket, limits);
        if result.is_err() {
            tmux::kill_new_server(dir);
            let _ = fs::remove_dir_all(dir);
        }
        result
    }

    fn prepare_new(
        &self,
        agent: &AgentId,
        dir: &Path,
        socket: &str,
        limits: &Limits,
    ) -> Result<Slot, PlatformError> {
        let token = format!("{}-{}", self.namespace, random_hex()?);
        let scoped = self.capabilities.delegated_memory;
        let session = tmux::create(dir, &self.executable, agent, &token, scoped, &self.slice)?;
        let pane = tmux::pane(dir, &session)?;
        let initial = procfs::evidence(pane.pane_pid)?
            .ok_or_else(|| other("tmux pane exited during setup"))?;
        let server = procfs::evidence(pane.server_pid)?
            .ok_or_else(|| other("tmux server exited during setup"))?;
        if pane.token != token
            || pane.agent != agent.0
            || initial.process.ppid != pane.server_pid
            || initial.cgroup != server.cgroup
        {
            return Err(refused(
                agent,
                "pane did not start in the dedicated tmux server's cgroup",
            ));
        }
        let scope = if scoped {
            let root = scope_of(agent, initial.cgroup.as_deref(), &self.slice)?;
            let group = cgroup::create_layout(&root, pane.server_pid, pane.pane_pid, limits)?;
            let agent_group = group.join(cgroup::AGENT);
            Some(Scope {
                inode: cgroup::inode(&group)?,
                tasks_inode: cgroup::inode(&agent_group.join("tasks"))?,
                children_inode: cgroup::inode(&agent_group.join(cgroup::CHILDREN))?,
                agent_inode: Some(cgroup::inode(&agent_group)?),
                builds_inode: Some(cgroup::inode(&group.join(cgroup::BUILDS))?),
                group,
            })
        } else {
            None
        };
        let placed = procfs::evidence(pane.pane_pid)?
            .ok_or_else(|| other("tmux pane exited during placement"))?;
        let expected = scope
            .as_ref()
            .map(|scope| cgroup::relative(&scope.agent_group().join(cgroup::PANE)))
            .transpose()?
            .or(initial.cgroup);
        if placed.cgroup != expected || initial.process.start_ticks != placed.process.start_ticks {
            return Err(refused(agent, "pane is outside the expected agent cgroup"));
        }
        let cgroup_inode = placed
            .cgroup
            .as_deref()
            .and_then(cgroup::absolute)
            .and_then(|path| cgroup::inode(&path).ok());
        let record = OwnershipRecord {
            agent: agent.clone(),
            owner_token: token,
            tmux_socket: socket.to_owned(),
            tmux_session: session,
            root_pid: pane.pane_pid,
            root_start_ticks: placed.process.start_ticks,
            cgroup: placed.cgroup.unwrap_or_default(),
            worktree: dir.to_owned(),
        };
        // Terminal leg (v0.2 naming over the unchanged v0.1 triple match).
        let mut slot = Slot {
            generation: mint_generation()?,
            placement: vivarium_core::runtime_model::Placement::Standalone
                .as_str()
                .to_owned(),
            launch: vivarium_core::runtime_model::Launch::Terminal
                .as_str()
                .to_owned(),
            leg: String::new(),
            record,
            boot_id: ownership::boot_id()?,
            pane_id: pane.pane_id,
            server_pid: pane.server_pid,
            server_ticks: server.process.start_ticks,
            scope,
            cgroup_inode,
            host_cgroup: None,
        };
        slot.leg = ownership::terminal_leg(&slot.record, &slot)
            .as_str()
            .to_owned();
        ownership::verify_terminal_leg(dir, &slot, &slot.record)?;
        tmux::configure_session(dir, &slot.record.tmux_session)?;
        if scoped {
            tmux::retain_failed_pane(dir, &slot.record.tmux_session)?;
        }
        write_json(&dir.join(ownership::METADATA), &slot)?;
        Ok(slot)
    }

    fn slot_dir(&self, agent: &AgentId) -> Result<PathBuf, PlatformError> {
        validate_id(agent)?;
        Ok(self.state.join(tmux::session(agent)))
    }

    fn lock(&self, agent: &AgentId) -> Result<File, PlatformError> {
        lock(&self.slot_dir(agent)?.with_extension("lock"))
    }

    fn verified(
        &self,
        agent: &AgentId,
        expected: Option<&OwnershipRecord>,
    ) -> Result<(PathBuf, Slot, Members), PlatformError> {
        let record = self
            .records
            .lock()
            .map_err(other)?
            .get(agent)
            .cloned()
            .ok_or_else(|| refused(agent, "no SQLite record was registered"))?;
        if expected.is_some_and(|expected| expected != &record) {
            return Err(refused(agent, "the requested run no longer owns the agent"));
        }
        let dir = self.slot_dir(agent)?;
        let slot = load_owned(&dir, agent)?;
        let members = ownership::verify_terminal_leg(&dir, &slot, &record)?;
        Ok((dir, slot, members))
    }

    pub fn prepare_build(
        &self,
        record: &OwnershipRecord,
        launcher_pid: u32,
    ) -> Result<Option<vivarium_core::gate::BuildCgroup>, PlatformError> {
        let _guard = self.lock(&record.agent)?;
        let dir = self.slot_dir(&record.agent)?;
        let slot = load_owned(&dir, &record.agent)?;
        let members = ownership::verify_terminal_leg(&dir, &slot, record)?;
        let Some(scope) = slot.scope else {
            return Ok(None);
        };
        if launcher_pid == slot.record.root_pid || !members.contains_key(&launcher_pid) {
            return Ok(None);
        }
        let Some(parent_inode) = scope.builds_inode else {
            return Ok(None);
        };
        let builds = build_branch(&scope)?.expect("scope has a build branch");
        let name = format!("build-{}", random_hex()?);
        let path = builds.path().join(&name);
        fs::create_dir(&path).map_err(|e| io_error(&path, e))?;
        Ok(Some(vivarium_core::gate::BuildCgroup {
            inode: cgroup::inode(&path)?,
            path: scope.group.join(cgroup::BUILDS).join(name),
            parent_inode,
        }))
    }

    pub fn build_usage(
        &self,
        build: &vivarium_core::gate::BuildCgroup,
    ) -> Result<vivarium_core::gate::BuildUsage, PlatformError> {
        cgroup::build_usage(build)
    }

    pub fn remove_build(
        &self,
        build: &vivarium_core::gate::BuildCgroup,
    ) -> Result<bool, PlatformError> {
        match cgroup::remove_build(build) {
            Ok(()) => Ok(true),
            Err(PlatformError::Io { source, .. }) if source.raw_os_error() == Some(libc::EBUSY) => {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    fn control_group<T>(
        &self,
        expected: &OwnershipRecord,
        operation: impl FnOnce(&Path) -> Result<T, PlatformError>,
    ) -> Result<T, PlatformError> {
        let agent = &expected.agent;
        let _guard = self.lock(agent)?;
        let (_, slot, _) = self.verified(agent, Some(expected))?;
        let scope = slot
            .scope
            .ok_or_else(|| unavailable("delegated agent cgroup"))?;
        let group = cgroup::Dir::open(&scope.group, scope.inode)?;
        operation(&group.path())
    }
}

/// Random nonzero slot generation. The daemon usually overwrites it with
/// the persisted launch generation through the handoff file (see
/// `launch_agent_with_registration`); direct sys launches keep this value.
fn mint_generation() -> Result<u64, PlatformError> {
    let hex = random_hex()?;
    let value = u64::from_str_radix(&hex[..16], 16).unwrap_or(1);
    Ok(if value == 0 { 1 } else { value })
}

fn load_owned(dir: &Path, agent: &AgentId) -> Result<Slot, PlatformError> {
    private_dir(dir, false)
        .and_then(|_| ownership::load(dir))
        .map_err(|err| refused(agent, err))
}

fn scope_of(
    agent: &AgentId,
    relative: Option<&str>,
    slice: &str,
) -> Result<PathBuf, PlatformError> {
    let unit = tmux::unit(agent);
    let group = relative
        .and_then(cgroup::absolute)
        .ok_or_else(|| refused(agent, "missing scope cgroup"))?;
    let valid = group.file_name().is_some_and(|name| name == unit.as_str())
        && group
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == slice)
        && fs::metadata(&group).is_ok_and(|metadata| metadata.uid() == crate::uid());
    if !valid {
        return Err(refused(
            agent,
            "pane started outside its delegated Vivarium scope",
        ));
    }
    let out = checked(
        Command::new("systemctl").args(["--user", "show", "-p", "ControlGroup,Delegate", &unit]),
        crate::SYSTEMD_TIMEOUT,
    )?;
    let props = String::from_utf8_lossy(&out.stdout);
    let expected = format!("ControlGroup={}", cgroup::relative(&group)?);
    if !props.lines().any(|line| line == "Delegate=yes")
        || !props.lines().any(|line| line == expected)
    {
        return Err(refused(agent, "scope is not delegated to Vivarium"));
    }
    Ok(group)
}

impl LinuxBackend {
    pub(crate) fn platform_host_memory(&self) -> Result<HostMemory, PlatformError> {
        procfs::host_memory()
    }

    pub(crate) fn platform_admission_limits(
        &self,
    ) -> Result<Vec<CgroupMemoryLimit>, PlatformError> {
        cgroup::admission_memory_limits(self.manager_group.as_deref(), &self.slice)
    }

    pub(crate) fn platform_host_psi(
        &self,
        resource: PsiResource,
    ) -> Result<Metric<Psi>, PlatformError> {
        Ok(procfs::host_psi(resource))
    }

    pub(crate) fn platform_create_agent_scope(
        &self,
        agent: &AgentId,
        limits: &Limits,
    ) -> Result<(), PlatformError> {
        let _guard = self.lock(agent)?;
        self.prepare(agent, &self.slot_dir(agent)?, limits)
            .map(|_| ())
    }

    pub(crate) fn platform_usage(&self, agent: &AgentId) -> Result<CgroupUsage, PlatformError> {
        let dir = self.slot_dir(agent)?;
        let slot = ownership::load(&dir)?;
        if let Some(scope) = slot.scope {
            let group = cgroup::Dir::open(
                &scope.agent_group(),
                scope.agent_inode.unwrap_or(scope.inode),
            )?;
            cgroup::usage(&group.path())
        } else {
            process_usage(&slot.record)
        }
    }

    pub(crate) fn platform_memory_events(&self, record: &OwnershipRecord) -> Option<MemoryEvents> {
        let dir = self.slot_dir(&record.agent).ok()?;
        let slot = load_owned(&dir, &record.agent).ok()?;
        ownership::record_matches(&dir, &slot, record).ok()?;
        if slot.boot_id != ownership::boot_id().ok()? {
            return None;
        }
        let scope = slot.scope?;
        // The hard limit is set on this dedicated workload cgroup. Its
        // hierarchical events include the pane and other workload children.
        let live = cgroup::Dir::open(&scope.group, scope.inode)
            .ok()
            .and_then(|group| {
                let path = group.path();
                Some((
                    cgroup::read(&path.join("memory.events")).ok()?,
                    cgroup::read(&path.join("memory.max")).ok()?,
                ))
            });
        // Once the scope is collected, fall back to the saved exit snapshot.
        let (text, max) = match live {
            Some(read) => read,
            None => {
                let exit =
                    crate::read_json::<tmux::ExitMemory>(&dir.join(tmux::EXIT_MEMORY)).ok()?;
                (exit.events, exit.max)
            }
        };
        Some(MemoryEvents {
            max: procfs::keyed_u64(&text, "max")?,
            oom: procfs::keyed_u64(&text, "oom")?,
            oom_kill: procfs::keyed_u64(&text, "oom_kill")?,
            oom_group_kill: procfs::keyed_u64(&text, "oom_group_kill").unwrap_or(0),
            memory_max: if max.trim() == "max" {
                None
            } else {
                Some(max.trim().parse().ok()?)
            },
        })
    }

    pub(crate) fn platform_exited_normally(&self, record: &OwnershipRecord) -> Option<bool> {
        self.workload_exit_status(record)
            .map(|status| libc::WIFEXITED(status))
    }

    pub(crate) fn platform_never_started(&self, record: &OwnershipRecord) -> bool {
        let Ok(dir) = self.slot_dir(&record.agent) else {
            return false;
        };
        let Ok(slot) = load_owned(&dir, &record.agent) else {
            return false;
        };
        ownership::record_matches(&dir, &slot, record).is_ok()
            && ownership::never_started(&dir).unwrap_or(false)
    }

    pub(crate) fn platform_pressure_controls(
        &self,
        agent: &AgentId,
    ) -> Result<PressureControls, PlatformError> {
        let _guard = self.lock(agent)?;
        let (_, slot, _) = self.verified(agent, None)?;
        let scope = slot
            .scope
            .ok_or_else(|| unavailable("delegated agent cgroup"))?;
        let group = cgroup::Dir::open(&scope.group, scope.inode)?;
        let group = group.path();
        let read = |file: &str| cgroup::read(&group.join(file));
        let memory_high = if self.capabilities.delegated_memory {
            let text = read("memory.high")?;
            Metric::Value(match text.trim() {
                "max" => None,
                bytes => Some(bytes.parse().map_err(other)?),
            })
        } else {
            Metric::Unavailable
        };
        let (cpu_weight, cpu_max) = if self.capabilities.delegated_cpu {
            let weight = read("cpu.weight")?;
            let quota = read("cpu.max")?;
            let (quota, period) = quota
                .trim()
                .split_once(' ')
                .ok_or_else(|| other("invalid cpu.max"))?;
            let period = period.parse().map_err(other)?;
            (
                Metric::Value(weight.trim().parse().map_err(other)?),
                Metric::Value(if quota == "max" {
                    None
                } else {
                    Some((quota.parse().map_err(other)?, period))
                }),
            )
        } else {
            (Metric::Unavailable, Metric::Unavailable)
        };
        let io_weight = if self.capabilities.delegated_io {
            let text = read("io.weight")?;
            let weight = text
                .lines()
                .find_map(|line| line.strip_prefix("default "))
                .ok_or_else(|| other("invalid io.weight"))?;
            Metric::Value(weight.parse().map_err(other)?)
        } else {
            Metric::Unavailable
        };
        let children_frozen = if self.capabilities.cgroup_freeze {
            let children = cgroup::Dir::open(
                &scope.agent_group().join(cgroup::CHILDREN),
                scope.children_inode,
            )?;
            let state = |dir: &cgroup::Dir| -> Result<_, PlatformError> {
                let path = dir.path();
                let requested = match cgroup::read(&path.join("cgroup.freeze"))?.trim() {
                    "0" => false,
                    "1" => true,
                    _ => return Err(other("invalid cgroup.freeze")),
                };
                Ok((requested, cgroup::event(&path, "frozen")? == 1))
            };
            let children = state(&children)?;
            let builds = build_branch(&scope)?.as_ref().map(state).transpose()?;
            // A partial freeze or thaw does not satisfy either requested state.
            Metric::Value(if builds.is_some_and(|builds| builds != children) {
                (true, false)
            } else {
                children
            })
        } else {
            Metric::Unavailable
        };
        Ok(PressureControls {
            page_size: cgroup::procfs_page_size()?,
            memory_high,
            cpu_weight,
            cpu_max,
            io_weight,
            children_frozen,
        })
    }

    pub(crate) fn platform_set_limits(
        &self,
        expected: &OwnershipRecord,
        limits: &Limits,
    ) -> Result<(), PlatformError> {
        self.control_group(expected, |group| cgroup::apply_limits(group, limits))
    }

    pub(crate) fn platform_reclaim(
        &self,
        expected: &OwnershipRecord,
        bytes: u64,
    ) -> Result<u64, PlatformError> {
        self.control_group(expected, |group| cgroup::reclaim(group, bytes))
    }

    pub(crate) fn platform_freeze_children(
        &self,
        expected: &OwnershipRecord,
        frozen: bool,
    ) -> Result<(), PlatformError> {
        let agent = &expected.agent;
        let _guard = self.lock(agent)?;
        let (dir, slot, mut members) = self.verified(agent, Some(expected))?;
        let scope = slot
            .scope
            .as_ref()
            .ok_or_else(|| unavailable("child cgroup freezer"))?;
        let agent_group = scope.agent_group();
        let children = cgroup::Dir::open(&agent_group.join(cgroup::CHILDREN), scope.children_inode)
            .map_err(|err| refused(agent, err))?;
        let builds = build_branch(scope)?;
        if !frozen {
            let thaw_children = cgroup::freeze(&children.path(), false);
            let thaw_builds = builds.map_or(Ok(()), |dir| cgroup::freeze(&dir.path(), false));
            return thaw_children.and(thaw_builds);
        }
        let group = cgroup::relative(&agent_group.join(cgroup::CHILDREN))?;
        let build_group = cgroup::relative(&scope.group.join(cgroup::BUILDS))?;
        let main = ownership::main_member(&dir, &members)?;
        if main
            .and_then(|e| e.cgroup.as_deref())
            .is_some_and(|path| Path::new(path).starts_with(&group))
        {
            return Err(refused(
                agent,
                "main workload was already moved into the child cgroup",
            ));
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        cgroup::freeze(&children.path(), true)?;
        let result = (|| loop {
            let main = ownership::main_member(&dir, &members)?.map(|e| e.process.pid);
            let mut moved = false;
            for member in members.values() {
                let pid = member.process.pid;
                if pid != slot.record.root_pid
                    && Some(pid) != main
                    && !member.cgroup.as_deref().is_some_and(|path| {
                        let path = Path::new(path);
                        path.starts_with(&group) || path.starts_with(&build_group)
                    })
                {
                    if let Some(_fd) = ownership::open_pidfd(member)? {
                        match cgroup::move_process(&children.path(), pid) {
                            Err(PlatformError::Io { source, .. })
                                if source.raw_os_error() == Some(libc::ESRCH) => {}
                            result => result?,
                        }
                    }
                    moved = true;
                }
            }
            if !moved {
                cgroup::freeze(&children.path(), true)?;
                return builds
                    .as_ref()
                    .map_or(Ok(()), |dir| cgroup::freeze(&dir.path(), true));
            }
            if Instant::now() >= deadline {
                return Err(other("could not settle the child cgroup"));
            }
            members = ownership::verify_terminal_leg(&dir, &slot, &slot.record)?;
        })();
        if result.is_err() {
            let _ = cgroup::freeze(&children.path(), false);
            if let Some(dir) = builds {
                let _ = cgroup::freeze(&dir.path(), false);
            }
        }
        result
    }

    pub(crate) fn platform_terminate_if(
        &self,
        expected: &OwnershipRecord,
        grace: Duration,
        mut authorize: Option<&mut dyn FnMut() -> Result<bool, PlatformError>>,
    ) -> Result<Option<usize>, PlatformError> {
        let agent = &expected.agent;
        let _guard = self.lock(agent)?;
        let conditional = authorize.is_some();
        let (dir, slot, mut members) = match self.verified(agent, Some(expected)) {
            Err(_) if conditional && self.agent_exited_locked(expected).unwrap_or(false) => {
                return Ok(Some(0));
            }
            result => result?,
        };
        if !conditional {
            thaw_for_stop(&slot);
        }
        let mut send_signals =
            |send: &mut dyn FnMut() -> Result<(), PlatformError>| -> Result<bool, PlatformError> {
                let checked = if let Some(check) = authorize.take() {
                    if !check()? {
                        return Ok(false);
                    }
                    true
                } else {
                    false
                };
                send()?;
                if checked {
                    // Deliver any pending graceful signal once the children thaw.
                    thaw_for_stop(&slot);
                }
                Ok(true)
            };
        let mut seen = BTreeMap::new();
        observe(&mut seen, &members);
        let main = match ownership::main_member(&dir, &members) {
            Ok(main) => main,
            Err(PlatformError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
                None
            }
            Err(err) => return Err(err),
        };
        if let Some(main) = main {
            if conditional && ownership::agent_exited(&dir, &slot, expected)? {
                return Ok(Some(0));
            }
            if !send_signals(&mut || ownership::signal(main, libc::SIGINT))? {
                return Ok(None);
            }
        } else if ownership::never_started(&dir)? {
            // The pane is still gated on a GO marker that will never arrive
            // (the launching daemon died after persisting ownership). There
            // is no workload main member to SIGINT, and the pane root is
            // excluded from the child signals below, so signal the verified
            // pane root itself. It has not installed its reaper yet.
            if conditional && ownership::agent_exited(&dir, &slot, expected)? {
                return Ok(Some(0));
            }
            if let Some(pane) = members.get(&slot.record.root_pid) {
                if !send_signals(&mut || ownership::signal(pane, libc::SIGTERM))? {
                    return Ok(None);
                }
            }
        }
        settle(&dir, &slot, grace)?;
        if !ownership::agent_exited(&dir, &slot, &slot.record)? {
            if let Some(current) = recheck(&dir, &slot)? {
                observe(&mut seen, &current);
                if (!conditional || current.keys().any(|pid| *pid != slot.record.root_pid))
                    && !send_signals(&mut || {
                        signal_children(&current, slot.record.root_pid, libc::SIGTERM)
                    })?
                {
                    return Ok(None);
                }
                settle(&dir, &slot, Duration::from_millis(200))?;
            }
        }
        let started = Instant::now();
        while !ownership::agent_exited(&dir, &slot, &slot.record)?
            && started.elapsed() < Duration::from_secs(3)
        {
            if !ownership::root_live(&slot.record)? {
                break;
            }
            let Some(current) = recheck(&dir, &slot)? else {
                break;
            };
            members = current;
            observe(&mut seen, &members);
            if !send_signals(&mut || {
                if ownership::never_started(&dir)? {
                    // cgroup.kill on the workload group and child signals
                    // both exclude the gated pane root; kill it directly.
                    if let Some(pane) = members.get(&slot.record.root_pid) {
                        ownership::signal(pane, libc::SIGKILL)?;
                    }
                } else if !kill_tasks(agent, &slot)? {
                    signal_children(&members, slot.record.root_pid, libc::SIGKILL)?;
                }
                Ok(())
            })? {
                return Ok(None);
            }
            thread::sleep(Duration::from_millis(20));
        }

        let mut remaining: BTreeSet<_> = ownership::live_members(&slot)?.into_iter().collect();
        for process in seen.values() {
            if ownership::still_live(process)? {
                remaining.insert(process.pid);
            }
        }
        remaining.extend(
            ownership::token_processes(&slot.record.owner_token, true)?
                .into_iter()
                .map(|(pid, _, _)| pid),
        );
        if remaining.is_empty() {
            self.forget_ownership(agent)?;
            wait_runtime(&dir, &slot)?;
            // Retain the launch receipt for restart/exited checks until this ID is reused.
        }
        Ok(Some(remaining.len()))
    }
}

fn thaw_for_stop(slot: &Slot) {
    // Frozen children cannot handle SIGINT/SIGTERM. Thaw them so the graceful
    // steps have a chance; cgroup.kill still covers a failed thaw.
    if let Some(scope) = slot.scope.as_ref() {
        if let Ok(children) = cgroup::Dir::open(
            &scope.agent_group().join(cgroup::CHILDREN),
            scope.children_inode,
        ) {
            let _ = cgroup::freeze(&children.path(), false);
        }
        if let Ok(Some(dir)) = build_branch(scope) {
            let _ = cgroup::freeze(&dir.path(), false);
        }
    }
}

fn recheck(dir: &Path, slot: &Slot) -> Result<Option<Members>, PlatformError> {
    match ownership::verify_terminal_leg(dir, slot, &slot.record) {
        Ok(members) => Ok(Some(members)),
        Err(_) if ownership::agent_exited(dir, slot, &slot.record)? => Ok(None),
        Err(err) => Err(err),
    }
}

fn wait_runtime(dir: &Path, slot: &Slot) -> Result<(), PlatformError> {
    if slot.scope.is_some()
        && !dir.join(tmux::EXITED).is_file()
        && ownership::agent_exited(dir, slot, &slot.record)?
    {
        finish_failed_pane(dir, slot)?;
    }
    let started = Instant::now();
    loop {
        let server_alive = procfs::process(slot.server_pid)?
            .is_some_and(|p| p.live() && p.start_ticks == slot.server_ticks);
        let scope_gone = slot.scope.as_ref().map_or(true, |scope| {
            !scope.group.parent().is_some_and(Path::exists)
        });
        if !server_alive && tmux::clear_dead_socket(dir)? && scope_gone {
            return Ok(());
        }
        if started.elapsed() > Duration::from_secs(2) {
            return Err(other(
                "the exited agent's tmux server or scope is still active",
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Called under the slot lock after the workload has no live members.
fn finish_failed_pane(dir: &Path, slot: &Slot) -> Result<(), PlatformError> {
    let Some(scope) = &slot.scope else {
        return Ok(());
    };
    if dir.join(tmux::EXITED).is_file() || slot.boot_id != ownership::boot_id()? {
        return Ok(());
    }
    let manager = cgroup::relative(&scope.group.with_file_name(cgroup::MANAGER))?;
    let Some(server) = procfs::evidence(slot.server_pid)?.filter(|server| {
        server.process.start_ticks == slot.server_ticks
            && server.cgroup.as_deref() == Some(&manager)
    }) else {
        return Ok(());
    };

    // Without the pane's receipt, publish the counters before releasing the
    // remaining scope member. A restarted daemon can retry either step.
    if !dir.join(tmux::EXIT_MEMORY).is_file() {
        tmux::record_exit_memory(dir, &scope.group, scope.inode)?;
    }
    ownership::signal(&server, libc::SIGTERM)
}

fn observe(seen: &mut BTreeMap<(u32, u64), Process>, members: &Members) {
    seen.extend(members.values().map(|member| {
        let process = &member.process;
        ((process.pid, process.start_ticks), process.clone())
    }));
}

fn settle(dir: &Path, slot: &Slot, duration: Duration) -> Result<(), PlatformError> {
    let started = Instant::now();
    while started.elapsed() < duration && !ownership::agent_exited(dir, slot, &slot.record)? {
        thread::sleep(Duration::from_millis(20).min(duration.saturating_sub(started.elapsed())));
    }
    Ok(())
}

fn signal_children(members: &Members, pane: u32, signal: i32) -> Result<(), PlatformError> {
    for member in members
        .values()
        .rev()
        .filter(|member| member.process.pid != pane)
    {
        ownership::signal(member, signal)?;
    }
    Ok(())
}

fn build_branch(scope: &Scope) -> Result<Option<cgroup::Dir>, PlatformError> {
    scope
        .builds_inode
        .map(|inode| {
            let workload = cgroup::Dir::open(&scope.group, scope.inode)?;
            cgroup::Dir::open(&workload.path().join(cgroup::BUILDS), inode)
        })
        .transpose()
}

fn kill_tasks(agent: &AgentId, slot: &Slot) -> Result<bool, PlatformError> {
    let Some(scope) = &slot.scope else {
        return Ok(false);
    };
    let tasks = cgroup::Dir::open(&scope.agent_group().join("tasks"), scope.tasks_inode)
        .map_err(|err| refused(agent, err))?;
    let mut supported = true;
    for group in [Some(tasks), build_branch(scope)?].into_iter().flatten() {
        let path = group.path();
        if !cgroup::populated(&path)? {
            continue;
        }
        match cgroup::write(&path.join("cgroup.kill"), "1", false) {
            Ok(()) => {}
            Err(PlatformError::Io { source, .. })
                if source.kind() == io::ErrorKind::NotFound
                    || source.raw_os_error() == Some(libc::EOPNOTSUPP) =>
            {
                supported = false
            }
            Err(err) => return Err(err),
        }
    }
    Ok(supported)
}

fn process_usage(record: &OwnershipRecord) -> Result<CgroupUsage, PlatformError> {
    if !ownership::root_live(record)? {
        return Err(unavailable("process-group root"));
    }
    let descendants: Vec<_> = procfs::tree(record.root_pid)?
        .into_iter()
        .filter(Process::live)
        .collect();
    if !descendants.iter().any(|process| {
        process.pid == record.root_pid && process.start_ticks == record.root_start_ticks
    }) {
        return Err(unavailable("process-group identity"));
    }
    let page_size = cgroup::procfs_page_size()?;
    let rss = descendants
        .iter()
        .try_fold(0_u64, |sum, process| sum.checked_add(process.rss_pages?))
        .and_then(|pages| pages.checked_mul(page_size))
        .ok_or_else(|| unavailable("process-group RSS"))?;
    let ticks = descendants
        .iter()
        .try_fold(0_u64, |sum, process| sum.checked_add(process.cpu_ticks?));
    // SAFETY: sysconf with _SC_CLK_TCK has no pointer arguments.
    let ticks_per_sec = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    let usec = ticks.and_then(|ticks| {
        let frequency = u64::try_from(ticks_per_sec)
            .ok()
            .filter(|frequency| *frequency > 0)?;
        u64::try_from(u128::from(ticks) * 1_000_000 / u128::from(frequency)).ok()
    });
    Ok(CgroupUsage {
        memory_current: rss,
        memory_peak: Metric::Unavailable,
        swap_current: Metric::Unavailable,
        cpu_usage_usec: procfs::metric(usec),
        pids: Metric::Value(descendants.len() as u64),
        oom_kill: Metric::Unavailable,
        memory_pressure: Metric::Unavailable,
    })
}
