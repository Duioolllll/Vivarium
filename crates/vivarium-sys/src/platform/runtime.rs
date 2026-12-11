//! Exit/supervisor-status observation and settle/signal primitives.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use vivarium_core::{AgentId, CgroupUsage, Metric, OwnershipRecord, PlatformError};

use crate::ownership::{self, refused, Scope, Slot};
use crate::procfs::{self, Process};
use crate::{cgroup, checked, other, private_dir, random_hex, tmux, unavailable};

use super::{LinuxBackend, Members};

impl LinuxBackend {
    pub fn agent_exited(&self, record: &OwnershipRecord) -> Result<bool, PlatformError> {
        let _guard = self.lock(&record.agent)?;
        self.agent_exited_locked(record)
    }

    pub(super) fn agent_exited_locked(
        &self,
        record: &OwnershipRecord,
    ) -> Result<bool, PlatformError> {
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

    pub(super) fn exited_without_slot(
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

    pub(super) fn supervisor_identity(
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
    pub(super) fn peek_supervisor_status(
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

    pub(super) fn consume_supervisor_status(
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

    pub(super) fn exited_file_status(&self, record: &OwnershipRecord) -> Option<i32> {
        let dir = self.slot_dir(&record.agent).ok()?;
        let slot = load_owned(&dir, &record.agent).ok()?;
        ownership::record_matches(&dir, &slot, record).ok()?;
        fs::read_to_string(dir.join(tmux::EXITED))
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    pub(super) fn workload_exit_status(&self, record: &OwnershipRecord) -> Option<i32> {
        // Peek only: consumption happens in agent_exit_code so an early
        // exited_normally cannot delete the sole copy before it is read.
        if let Some(status) = self.peek_supervisor_status(record) {
            return Some(status.raw_status);
        }
        self.exited_file_status(record)
    }
}

/// Random nonzero slot generation. The daemon usually overwrites it with
/// the persisted launch generation through the handoff file (see
/// `launch_agent_with_registration`); direct sys launches keep this value.
pub(super) fn mint_generation() -> Result<u64, PlatformError> {
    let hex = random_hex()?;
    let value = u64::from_str_radix(&hex[..16], 16).unwrap_or(1);
    Ok(if value == 0 { 1 } else { value })
}

pub(super) fn load_owned(dir: &Path, agent: &AgentId) -> Result<Slot, PlatformError> {
    private_dir(dir, false)
        .and_then(|_| ownership::load(dir))
        .map_err(|err| refused(agent, err))
}

pub(super) fn scope_of(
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
pub(super) fn thaw_for_stop(slot: &Slot) {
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

pub(super) fn recheck(dir: &Path, slot: &Slot) -> Result<Option<Members>, PlatformError> {
    match ownership::verify_terminal_leg(dir, slot, &slot.record) {
        Ok(members) => Ok(Some(members)),
        Err(_) if ownership::agent_exited(dir, slot, &slot.record)? => Ok(None),
        Err(err) => Err(err),
    }
}

pub(super) fn wait_runtime(dir: &Path, slot: &Slot) -> Result<(), PlatformError> {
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
pub(super) fn finish_failed_pane(dir: &Path, slot: &Slot) -> Result<(), PlatformError> {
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

pub(super) fn observe(seen: &mut BTreeMap<(u32, u64), Process>, members: &Members) {
    seen.extend(members.values().map(|member| {
        let process = &member.process;
        ((process.pid, process.start_ticks), process.clone())
    }));
}

pub(super) fn settle(dir: &Path, slot: &Slot, duration: Duration) -> Result<(), PlatformError> {
    let started = Instant::now();
    while started.elapsed() < duration && !ownership::agent_exited(dir, slot, &slot.record)? {
        thread::sleep(Duration::from_millis(20).min(duration.saturating_sub(started.elapsed())));
    }
    Ok(())
}

pub(super) fn signal_children(
    members: &Members,
    pane: u32,
    signal: i32,
) -> Result<(), PlatformError> {
    for member in members
        .values()
        .rev()
        .filter(|member| member.process.pid != pane)
    {
        ownership::signal(member, signal)?;
    }
    Ok(())
}

pub(super) fn build_branch(scope: &Scope) -> Result<Option<cgroup::Dir>, PlatformError> {
    scope
        .builds_inode
        .map(|inode| {
            let workload = cgroup::Dir::open(&scope.group, scope.inode)?;
            cgroup::Dir::open(&workload.path().join(cgroup::BUILDS), inode)
        })
        .transpose()
}

pub(super) fn kill_tasks(agent: &AgentId, slot: &Slot) -> Result<bool, PlatformError> {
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

pub(super) fn process_usage(record: &OwnershipRecord) -> Result<CgroupUsage, PlatformError> {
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
