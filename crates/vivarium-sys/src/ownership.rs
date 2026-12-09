//! Runtime evidence backed by a caller-provided SQLite ownership record.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use vivarium_core::{AgentId, OwnershipRecord, PlatformError};

use crate::procfs::{self, Evidence, Process};
use crate::{cgroup, io_error, other, read_json, tmux};

pub(crate) const METADATA: &str = "ownership.json";

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Scope {
    pub(crate) group: PathBuf,
    pub(crate) inode: u64,
    pub(crate) tasks_inode: u64,
    pub(crate) children_inode: u64,
    #[serde(default)]
    pub(crate) agent_inode: Option<u64>,
    #[serde(default)]
    pub(crate) builds_inode: Option<u64>,
}

impl Scope {
    pub(crate) fn agent_group(&self) -> PathBuf {
        if self.agent_inode.is_some() {
            self.group.join(cgroup::AGENT)
        } else {
            self.group.clone()
        }
    }
}

fn default_placement() -> String {
    vivarium_core::runtime_model::Placement::Standalone
        .as_str()
        .to_owned()
}

fn default_launch() -> String {
    vivarium_core::runtime_model::Launch::Terminal
        .as_str()
        .to_owned()
}

fn default_leg() -> String {
    "terminal".into()
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Slot {
    pub(crate) record: OwnershipRecord,
    pub(crate) boot_id: String,
    pub(crate) pane_id: String,
    pub(crate) server_pid: u32,
    pub(crate) server_ticks: u64,
    pub(crate) scope: Option<Scope>,
    /// Slot generation minted at prepare time; the daemon may overwrite it
    /// with the persisted launch generation via the handoff file before the
    /// GO file is written. The supervisor copies it into its status file.
    #[serde(default)]
    pub(crate) generation: u64,
    /// Inode of the pane cgroup recorded at prepare time (v0.2 field).
    #[serde(default)]
    pub(crate) cgroup_inode: Option<u64>,
    /// Harness host cgroup for Nested rows; always unknown for Terminal.
    #[serde(default)]
    pub(crate) host_cgroup: Option<String>,
    /// v0.2 placement name (frozen `Placement::as_str`); rows written by
    /// v0.1 have no such field and default to standalone.
    #[serde(default = "default_placement")]
    pub(crate) placement: String,
    /// v0.2 launch name (frozen `Launch::as_str`).
    #[serde(default = "default_launch")]
    pub(crate) launch: String,
    /// v0.2 ownership leg name (`OwnershipLeg::Terminal` -> "terminal").
    #[serde(default = "default_leg")]
    pub(crate) leg: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct OrphanReport {
    pub recovered: Vec<AgentId>,
    pub rows_without_process: Vec<AgentId>,
    pub mismatches: BTreeMap<AgentId, String>,
    pub unregistered_slots: BTreeMap<AgentId, Vec<u32>>,
    pub token_orphans: Vec<u32>,
}

pub(crate) fn boot_id() -> Result<String, PlatformError> {
    let path = Path::new("/proc/sys/kernel/random/boot_id");
    Ok(fs::read_to_string(path)
        .map_err(|e| io_error(path, e))?
        .trim()
        .to_owned())
}

pub(crate) fn refused(agent: &AgentId, reason: impl std::fmt::Display) -> PlatformError {
    PlatformError::NotOwned {
        agent: agent.clone(),
        reason: reason.to_string(),
    }
}

/// Build the frozen `OwnershipLeg::Terminal` proof for a verified v0.1
/// triple-match record (SQLite row + tmux owner token + /proc identity).
/// Naming/type only: the checks in [`verify_terminal_leg`] are unchanged.
pub(crate) fn terminal_leg(
    record: &OwnershipRecord,
    slot: &Slot,
) -> vivarium_core::runtime_model::OwnershipLeg {
    vivarium_core::runtime_model::OwnershipLeg::Terminal(
        vivarium_core::runtime_model::TerminalOwnershipProof {
            owner_token: record.owner_token.clone(),
            root_pid: record.root_pid,
            root_start_ticks: record.root_start_ticks,
            cgroup: record.cgroup.clone(),
            ancestry: vec![slot.server_pid, record.root_pid],
        },
    )
}

/// The Terminal ownership leg (ARCH §3): the v0.1 triple match, same
/// checks, same order, same outcomes as before v0.2.
pub(crate) fn verify_terminal_leg(
    dir: &Path,
    slot: &Slot,
    record: &OwnershipRecord,
) -> Result<BTreeMap<u32, Evidence>, PlatformError> {
    let check = || {
        record_matches(dir, slot, record)?;
        if slot.boot_id != boot_id()? {
            return Err(other("Linux boot ID changed"));
        }
        let pane = tmux::pane(dir, &record.tmux_session)?;
        if pane.session != record.tmux_session
            || pane.name != tmux::session(&record.agent)
            || pane.pane_id != slot.pane_id
            || pane.pane_pid != record.root_pid
            || pane.server_pid != slot.server_pid
            || pane.agent != record.agent.0
            || pane.token != record.owner_token
        {
            return Err(other("tmux session metadata changed"));
        }
        let server =
            procfs::evidence(slot.server_pid)?.ok_or_else(|| other("tmux server disappeared"))?;
        if server.process.start_ticks != slot.server_ticks {
            return Err(other("tmux server PID identity changed"));
        }
        let anchor =
            procfs::evidence(record.root_pid)?.ok_or_else(|| other("pane process disappeared"))?;
        if anchor.process.start_ticks != record.root_start_ticks
            || anchor.process.ppid != slot.server_pid
            || anchor.cgroup.as_deref().unwrap_or("") != record.cgroup
            || anchor.process.pgid != record.root_pid
            || anchor.process.sid != record.root_pid
        {
            return Err(other("pane PID identity, session or cgroup changed"));
        }
        for attempt in 0..3 {
            match verify_members(slot, &anchor) {
                Ok(members) => return Ok(members),
                Err(err) if attempt == 2 => return Err(err),
                Err(_) => std::thread::yield_now(),
            }
        }
        unreachable!()
    };
    check().map_err(|err| refused(&record.agent, err))
}

pub(crate) fn record_matches(
    dir: &Path,
    slot: &Slot,
    record: &OwnershipRecord,
) -> Result<(), PlatformError> {
    if record != &slot.record
        || record.owner_token.is_empty()
        || Path::new(&record.tmux_socket) != tmux::socket(dir)
    {
        return Err(refused(
            &record.agent,
            "SQLite record disagrees with the launch identity",
        ));
    }
    if let Some(scope) = &slot.scope {
        let unit = tmux::unit(&record.agent);
        if scope.group.file_name().and_then(|name| name.to_str()) != Some(cgroup::WORKLOAD)
            || scope
                .group
                .parent()
                .and_then(Path::file_name)
                .and_then(|name| name.to_str())
                != Some(&unit)
            || cgroup::absolute(&record.cgroup).as_deref()
                != Some(&scope.agent_group().join(cgroup::PANE))
        {
            return Err(refused(&record.agent, "unexpected scope layout"));
        }
    }
    Ok(())
}

fn verify_members(
    slot: &Slot,
    anchor: &Evidence,
) -> Result<BTreeMap<u32, Evidence>, PlatformError> {
    let root = anchor.process.pid;
    let table = procfs::processes()?;
    let descendants: BTreeSet<_> = table
        .values()
        .filter(|p| p.live() && procfs::descendant(p.pid, root, &table))
        .map(|p| p.pid)
        .collect();
    if table.get(&root).map(|p| p.start_ticks) != Some(anchor.process.start_ticks)
        || !descendants.contains(&root)
    {
        return Err(other("pane process changed during ancestry check"));
    }
    let mut members = BTreeMap::new();
    if let Some(scope) = &slot.scope {
        cgroup::Dir::open(&scope.group, scope.inode)?;
        let tasks = cgroup::relative(&scope.agent_group().join("tasks"))?;
        let builds = cgroup::relative(&scope.group.join(cgroup::BUILDS))?;
        if let Some(inode) = scope.agent_inode {
            cgroup::Dir::open(&scope.agent_group(), inode)?;
        }
        if let Some(inode) = scope.builds_inode {
            cgroup::Dir::open(&scope.group.join(cgroup::BUILDS), inode)?;
        }
        for pid in cgroup::members(&scope.group)? {
            if let Some(evidence) = procfs::evidence(pid)? {
                let same_snapshot = table
                    .get(&pid)
                    .is_some_and(|p| p.start_ticks == evidence.process.start_ticks);
                let in_expected_group = if pid == root {
                    evidence.cgroup == anchor.cgroup
                } else {
                    evidence.cgroup.as_deref().is_some_and(|group| {
                        let group = Path::new(group);
                        group.starts_with(&tasks)
                            || (scope.builds_inode.is_some() && group.starts_with(&builds))
                    })
                };
                if !same_snapshot || !in_expected_group || !descendants.contains(&pid) {
                    return Err(other(format!(
                        "cgroup PID {pid} lacks matching ancestry or placement"
                    )));
                }
                members.insert(pid, evidence);
            }
        }
        for pid in descendants.difference(&members.keys().copied().collect()) {
            if still_live(table.get(pid).expect("PID from table"))? {
                return Err(other(format!(
                    "descendant PID {pid} is outside the workload group"
                )));
            }
        }
    } else {
        for p in table.values().filter(|p| p.live()) {
            if p.pgid == root && !descendants.contains(&p.pid) {
                return Err(other(format!(
                    "process-group PID {} lacks matching ancestry",
                    p.pid
                )));
            }
            if descendants.contains(&p.pid) {
                if let Some(evidence) =
                    procfs::evidence(p.pid)?.filter(|e| e.process.start_ticks == p.start_ticks)
                {
                    if evidence.cgroup != anchor.cgroup {
                        return Err(other(format!("descendant PID {} changed cgroups", p.pid)));
                    }
                    members.insert(p.pid, evidence);
                }
            }
        }
    }
    if !members.contains_key(&root) {
        return Err(other("pane process changed during membership check"));
    }
    Ok(members)
}

pub(crate) fn still_live(process: &Process) -> Result<bool, PlatformError> {
    Ok(procfs::process(process.pid)?
        .is_some_and(|p| p.live() && p.start_ticks == process.start_ticks))
}

pub(crate) fn root_live(record: &OwnershipRecord) -> Result<bool, PlatformError> {
    Ok(procfs::process(record.root_pid)?
        .is_some_and(|p| p.live() && p.start_ticks == record.root_start_ticks))
}

pub(crate) fn live_members(slot: &Slot) -> Result<Vec<u32>, PlatformError> {
    if let Some(scope) = &slot.scope {
        match cgroup::Dir::open(&scope.group, scope.inode) {
            Ok(_) => {
                return cgroup::members(&scope.group)?
                    .into_iter()
                    .filter_map(|pid| {
                        procfs::evidence(pid)
                            .map(|e| e.map(|e| e.process.pid))
                            .transpose()
                    })
                    .collect();
            }
            Err(PlatformError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    let tree = procfs::tree(slot.record.root_pid)?;
    if !tree
        .iter()
        .any(|p| p.pid == slot.record.root_pid && p.start_ticks == slot.record.root_start_ticks)
    {
        return Ok(Vec::new());
    }
    Ok(tree
        .into_iter()
        .filter(Process::live)
        .map(|p| p.pid)
        .collect())
}

pub(crate) fn agent_exited(
    dir: &Path,
    slot: &Slot,
    record: &OwnershipRecord,
) -> Result<bool, PlatformError> {
    record_matches(dir, slot, record)?;
    if slot.boot_id != boot_id()? {
        return Ok(true);
    }
    if root_live(record)? || !live_members(slot)?.is_empty() {
        return Ok(false);
    }
    if !token_processes(&record.owner_token, true)?.is_empty() {
        return Ok(false);
    }
    if dir.join(tmux::EXITED).exists() || slot.scope.is_some() || never_started(dir)? {
        return Ok(true);
    }
    Err(other(
        "pane disappeared without confirming it reaped its descendants",
    ))
}

pub(crate) fn never_started(dir: &Path) -> Result<bool, PlatformError> {
    let started = dir.join(tmux::STARTED);
    match fs::symlink_metadata(&started) {
        Ok(_) => return Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_error(&started, e)),
    }
    for marker in [tmux::GO, tmux::SPAWN_FAILED] {
        match fs::symlink_metadata(dir.join(marker)) {
            Ok(metadata) if marker == tmux::SPAWN_FAILED && metadata.is_file() => return Ok(true),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound && marker == tmux::GO => return Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_error(dir, e)),
        }
    }
    Ok(false)
}

/// Inspect same-UID processes for Vivarium ownership markers. Environment
/// evidence is only used to report orphans and never authorizes a signal.
pub(crate) fn token_processes(
    token: &str,
    exact: bool,
) -> Result<Vec<(u32, String, String)>, PlatformError> {
    matching_processes(tmux::OWNER_ENV, token, exact)
}

pub(crate) fn slot_preparing(agent: &AgentId, prefix: &str) -> Result<bool, PlatformError> {
    Ok(matching_processes(tmux::PREPARING_ENV, prefix, false)?
        .iter()
        .any(|(_, id, _)| id == &agent.0))
}

fn matching_processes(
    variable: &str,
    token: &str,
    exact: bool,
) -> Result<Vec<(u32, String, String)>, PlatformError> {
    let mut result = Vec::new();
    for pid in procfs::pids()? {
        let dir = Path::new("/proc").join(pid.to_string());
        if !dir.metadata().is_ok_and(|m| m.uid() == crate::uid()) {
            continue;
        }
        let bytes = match procfs::read_process(&dir.join("environ")) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => continue,
            Err(PlatformError::Io { source, .. })
                if source.kind() == io::ErrorKind::PermissionDenied =>
            {
                continue
            }
            Err(err) => return Err(err),
        };
        let lookup = |key: &str| {
            bytes.split(|byte| *byte == 0).find_map(|entry| {
                let (name, value) = entry.split_at_checked(key.len())?;
                if name != key.as_bytes() {
                    return None;
                }
                std::str::from_utf8(value.strip_prefix(b"=")?).ok()
            })
        };
        if let Some(value) = lookup(variable) {
            if (exact && value == token) || (!exact && value.starts_with(token)) {
                let agent = lookup(tmux::AGENT_ENV).unwrap_or("");
                result.push((pid, agent.to_owned(), value.to_owned()));
            }
        }
    }
    result.sort_unstable();
    Ok(result)
}

pub(crate) fn signal(member: &Evidence, signal: i32) -> Result<(), PlatformError> {
    if let Some(fd) = open_pidfd(member)? {
        // SAFETY: fd is a live pidfd, null siginfo requests the default kernel payload.
        let status = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                fd.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        if status == -1 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::ESRCH) {
                return Err(io_error(
                    &Path::new("/proc").join(member.process.pid.to_string()),
                    err,
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn open_pidfd(member: &Evidence) -> Result<Option<OwnedFd>, PlatformError> {
    let pid = member.process.pid;
    // SAFETY: pid is a positive numeric process identifier, flags must be 0.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd == -1 {
        let err = io::Error::last_os_error();
        return if err.raw_os_error() == Some(libc::ESRCH) {
            Ok(None)
        } else {
            Err(io_error(&Path::new("/proc").join(pid.to_string()), err))
        };
    }
    // SAFETY: a successful pidfd_open returned a new file descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    let verified = procfs::evidence(pid)?.is_some_and(|current| {
        current.process.start_ticks == member.process.start_ticks && current.cgroup == member.cgroup
    });
    Ok(verified.then_some(fd))
}

pub(crate) fn load(dir: &Path) -> Result<Slot, PlatformError> {
    read_json(&dir.join(METADATA))
}

pub(crate) fn main_member<'a>(
    dir: &Path,
    members: &'a BTreeMap<u32, Evidence>,
) -> Result<Option<&'a Evidence>, PlatformError> {
    let started = read_json::<tmux::Started>(&dir.join(tmux::STARTED))?;
    Ok(members
        .get(&started.pid)
        .filter(|member| Some(member.process.start_ticks) == started.ticks))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_leg_carries_the_v01_triple_match_evidence() {
        let record = OwnershipRecord {
            agent: AgentId("a1".into()),
            owner_token: "tok".into(),
            tmux_socket: "/s".into(),
            tmux_session: "$1".into(),
            root_pid: 42,
            root_start_ticks: 777,
            cgroup: "system.slice/agent-a1.scope/workload/pane".into(),
            worktree: PathBuf::from("/wt"),
        };
        let slot = Slot {
            record: record.clone(),
            boot_id: "boot".into(),
            pane_id: "%1".into(),
            server_pid: 9,
            server_ticks: 100,
            scope: None,
            generation: 0,
            cgroup_inode: None,
            host_cgroup: None,
            placement: default_placement(),
            launch: default_launch(),
            leg: default_leg(),
        };
        let leg = terminal_leg(&record, &slot);
        assert_eq!(leg.as_str(), "terminal");
        assert!(leg.can_control());
        assert_eq!(leg.root_pid(), 42);
        assert_eq!(leg.root_start_ticks(), 777);
        match &leg {
            vivarium_core::runtime_model::OwnershipLeg::Terminal(proof) => {
                assert_eq!(proof.owner_token, "tok");
                assert_eq!(proof.ancestry, vec![9, 42]);
            }
            other => panic!("expected Terminal leg, got {other:?}"),
        }
        // A v0.1 slot JSON without any v0.2 fields still loads, with the
        // Terminal defaults (existing rows keep the triple-match rule).
        let legacy = serde_json::to_value(&slot).unwrap();
        let mut legacy = legacy.as_object().unwrap().clone();
        for field in [
            "generation",
            "cgroup_inode",
            "host_cgroup",
            "placement",
            "launch",
            "leg",
        ] {
            legacy.remove(field);
        }
        let loaded: Slot = serde_json::from_value(serde_json::Value::Object(legacy)).unwrap();
        assert_eq!(loaded.generation, 0);
        assert_eq!(loaded.cgroup_inode, None);
        assert_eq!(loaded.placement, "standalone");
        assert_eq!(loaded.launch, "terminal");
        assert_eq!(loaded.leg, "terminal");
    }
}
