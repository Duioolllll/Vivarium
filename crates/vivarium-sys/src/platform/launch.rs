//! Slot preparation and agent launch/registration.

use std::env;
use std::fs::{self, DirBuilder, File};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use vivarium_core::{AgentId, Limits, OwnershipRecord, PlatformError};

use crate::ownership::{self, refused, Scope, Slot};
use crate::procfs;
use crate::{
    cgroup, io_error, lock, other, private_dir, random_hex, tmux, unavailable, validate_id,
    write_json,
};

use super::{
    build_branch, load_owned, mint_generation, scope_of, wait_runtime, LinuxBackend, Members,
};

impl LinuxBackend {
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

    pub(super) fn clear_unstarted(&self, dir: &Path, slot: &Slot) {
        // B8: a generation handoff written by a failed/cancelled
        // registration must never be adopted by a later launch.
        let _ = fs::remove_file(dir.join(crate::supervise::GENERATION_HANDOFF));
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
    pub(super) fn prepare(
        &self,
        agent: &AgentId,
        dir: &Path,
        limits: &Limits,
    ) -> Result<Slot, PlatformError> {
        let previous = self.load_slot(dir, agent)?;
        self.prepare_slot(agent, dir, previous, limits)
    }

    pub(super) fn load_slot(
        &self,
        dir: &Path,
        agent: &AgentId,
    ) -> Result<Option<Slot>, PlatformError> {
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

    pub(super) fn prepare_slot(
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

    pub(super) fn prepare_new(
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

    pub(super) fn slot_dir(&self, agent: &AgentId) -> Result<PathBuf, PlatformError> {
        validate_id(agent)?;
        Ok(self.state.join(tmux::session(agent)))
    }

    pub(super) fn lock(&self, agent: &AgentId) -> Result<File, PlatformError> {
        lock(&self.slot_dir(agent)?.with_extension("lock"))
    }

    pub(super) fn verified(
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

    pub(super) fn control_group<T>(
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clear_unstarted_removes_stale_generation_handoff() {
        // B8 regression: a handoff left by a failed/cancelled
        // registration must not survive clear_unstarted for the
        // next launch to adopt.
        let dir = tempfile::tempdir().unwrap();
        let backend = LinuxBackend::new(dir.path().join("state")).unwrap();
        let slot_dir = dir.path().join("slot");
        fs::create_dir_all(&slot_dir).unwrap();
        fs::write(slot_dir.join(crate::supervise::GENERATION_HANDOFF), "99").unwrap();
        let slot = Slot {
            record: OwnershipRecord {
                agent: AgentId("a3f2".into()),
                owner_token: "tok".into(),
                tmux_socket: slot_dir.join("sock").to_string_lossy().into_owned(),
                tmux_session: "$0".into(),
                root_pid: 999_999,
                root_start_ticks: 1,
                cgroup: String::new(),
                worktree: dir.path().to_owned(),
            },
            boot_id: "boot".into(),
            pane_id: "%0".into(),
            server_pid: 999_999,
            server_ticks: 1,
            scope: None,
            generation: 3,
            cgroup_inode: None,
            host_cgroup: None,
            placement: "standalone".into(),
            launch: "terminal".into(),
            leg: String::new(),
        };
        backend.clear_unstarted(&slot_dir, &slot);
        assert!(
            !slot_dir.join(crate::supervise::GENERATION_HANDOFF).exists(),
            "stale generation handoff must be cleared"
        );
    }
}
