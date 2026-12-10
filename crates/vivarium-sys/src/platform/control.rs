//! Core-`Platform` control surface (limits/pressure/terminate).

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use vivarium_core::admission::CgroupMemoryLimit;
use vivarium_core::{
    AgentId, CgroupUsage, HostMemory, Limits, MemoryEvents, Metric, OwnershipRecord, PlatformError,
    PressureControls, Psi, PsiResource,
};

use crate::ownership::{self, refused};
use crate::procfs;
use crate::{cgroup, other, tmux, unavailable};

use super::{
    build_branch, kill_tasks, load_owned, observe, process_usage, recheck, settle, signal_children,
    thaw_for_stop, wait_runtime, LinuxBackend,
};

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
