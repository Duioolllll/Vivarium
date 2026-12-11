//! cgroup v2 control and accounting within a Vivarium-owned scope.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use vivarium_core::admission::{CgroupMemoryLimit, MemoryControl};
use vivarium_core::gate::{BuildCgroup, BuildUsage};
use vivarium_core::{CgroupUsage, Limits, PlatformError, Psi, MIB};

use crate::procfs::{self, keyed_u64, metric};
use crate::{io_error, other, unavailable};

pub const MOUNT: &str = "/sys/fs/cgroup";
/// Default slice name (D93); the daemon threads the configured value
/// everywhere instead of reading this constant at call sites.
pub const VIVARIUM_SLICE: &str = "vivarium.slice";
pub(crate) const MANAGER: &str = "manager";
pub(crate) const WORKLOAD: &str = "workload";
pub(crate) const AGENT: &str = "agent";
pub(crate) const PANE: &str = "pane";
pub(crate) const MAIN: &str = "tasks/main";
pub(crate) const CHILDREN: &str = "tasks/children";
pub(crate) const BUILDS: &str = "builds";
pub(crate) const CONTROLLERS: [&str; 4] = ["memory", "pids", "cpu", "io"];
const MANAGER_MEMORY_MAX: u64 = 64 * MIB;

pub fn unified() -> bool {
    fs::read_to_string("/proc/self/mounts").is_ok_and(|mounts| {
        mounts.lines().any(|line| {
            line.split_whitespace()
                .skip(1)
                .take(2)
                .eq([MOUNT, "cgroup2"])
        })
    })
}

pub fn absolute(group: &str) -> Option<PathBuf> {
    let path = Path::new(group);
    if !path.is_absolute()
        || !path
            .components()
            .skip(1)
            .all(|c| matches!(c, Component::Normal(_)))
    {
        return None;
    }
    Some(Path::new(MOUNT).join(path.strip_prefix("/").ok()?))
}

/// Cgroup path of `slice` relative to the user manager, following
/// systemd slice nesting: `a-b-c.slice` lives at
/// `a.slice/a-b.slice/a-b-c.slice` under the manager. This is the
/// single mapping every slice join must use; a flat `join(slice)`
/// silently misses dashed slices. `None` for names
/// [`vivarium_core::config::valid_slice_name`] refuses.
pub fn slice_rel_path(slice: &str) -> Option<PathBuf> {
    if !vivarium_core::config::valid_slice_name(slice) {
        return None;
    }
    let stem = slice.strip_suffix(".slice")?;
    let mut path = PathBuf::new();
    let mut prefix = String::new();
    for part in stem.split('-') {
        if part.is_empty() {
            return None;
        }
        if !prefix.is_empty() {
            prefix.push('-');
        }
        prefix.push_str(part);
        path.push(format!("{prefix}.slice"));
    }
    Some(path)
}

/// `manager` group joined with the nested slice path (see
/// [`slice_rel_path`]); the one way to locate a slice cgroup.
pub fn slice_under(manager: &Path, slice: &str) -> Option<PathBuf> {
    Some(manager.join(slice_rel_path(slice)?))
}

/// The systemd user-manager cgroup group of this process, truncated
/// from `/proc/self/cgroup` at the `user@{uid}.service` component
/// (the same manager group `doctor::detect_with_group` reports).
pub fn user_manager_group() -> Option<String> {
    let text = fs::read_to_string("/proc/self/cgroup").ok()?;
    let line = text.lines().find(|line| line.starts_with("0::"))?;
    truncate_user_manager_group(&line[3..])
}

/// Truncate a cgroup path after its `user@<uid>.service` component.
/// Matches any numeric uid (not the caller's euid): inside a user
/// namespace the daemon's euid maps to 0 while its cgroup still
/// lives under the host `user@<host-uid>.service` (D2/s8 wedge).
fn truncate_user_manager_group(path: &str) -> Option<String> {
    let mut group = String::new();
    for component in path.split('/').filter(|part| !part.is_empty()) {
        group.push('/');
        group.push_str(component);
        let is_manager = component
            .strip_prefix("user@")
            .and_then(|rest| rest.strip_suffix(".service"))
            .is_some_and(|uid| !uid.is_empty() && uid.bytes().all(|b| b.is_ascii_digit()));
        if is_manager {
            return Some(group);
        }
    }
    None
}

/// Build the exec/spawn scope cgroup path for `unit` under `slice`:
/// user-manager group (from this process's cgroup) + nested slice
/// path + unit. `None` when the manager group is unavailable or a
/// name is invalid, so callers never record a guessed path.
pub fn agent_scope_path(slice: &str, unit: &str) -> Option<String> {
    let manager = user_manager_group()?;
    agent_scope_path_in(&manager, slice, unit)
}

fn agent_scope_path_in(manager: &str, slice: &str, unit: &str) -> Option<String> {
    fn component(name: &str) -> bool {
        !name.is_empty()
            && name != "."
            && name != ".."
            && Path::new(name).components().count() == 1
            && matches!(
                Path::new(name).components().next(),
                Some(Component::Normal(_))
            )
    }
    if !component(unit) {
        return None;
    }
    // Validate the manager group shape before composing (absolute,
    // Normal components only) via the same rule as `absolute`.
    absolute(manager)?;
    let rel = slice_rel_path(slice)?;
    Some(format!(
        "{}/{}/{}",
        manager.trim_end_matches('/'),
        rel.display(),
        unit
    ))
}

pub(crate) fn relative(path: &Path) -> Result<String, PlatformError> {
    let suffix = path
        .strip_prefix(MOUNT)
        .map_err(|_| other("invalid cgroup path"))?;
    Ok(format!("/{}", suffix.display()))
}

pub(crate) fn read(path: &Path) -> Result<String, PlatformError> {
    fs::read_to_string(path).map_err(|e| io_error(path, e))
}

pub(crate) fn write(
    path: &Path,
    value: impl AsRef<[u8]>,
    nonblocking: bool,
) -> Result<(), PlatformError> {
    OpenOptions::new()
        .write(true)
        .custom_flags(if nonblocking { libc::O_NONBLOCK } else { 0 })
        .open(path)
        .and_then(|mut file| file.write_all(value.as_ref()))
        .map_err(|e| io_error(path, e))
}

pub(crate) fn controllers(path: &Path) -> BTreeSet<String> {
    read(&path.join("cgroup.controllers"))
        .map(|text| text.split_whitespace().map(str::to_owned).collect())
        .unwrap_or_default()
}

/// The slice can be absent before the first transient scope starts. Each
/// surviving ancestor's usage includes any other workloads sharing its limit.
pub(crate) fn admission_memory_limits(
    manager: Option<&Path>,
    slice: &str,
) -> Result<Vec<CgroupMemoryLimit>, PlatformError> {
    let manager = manager.ok_or_else(|| unavailable("Vivarium cgroup hierarchy"))?;
    admission_memory_limits_at(manager, slice, Path::new(MOUNT))
}

fn admission_memory_limits_at(
    manager: &Path,
    slice: &str,
    root: &Path,
) -> Result<Vec<CgroupMemoryLimit>, PlatformError> {
    let slice_path = slice_under(manager, slice)
        .ok_or_else(|| other(format!("invalid slice name {slice:?}")))?;
    memory_limits(&slice_path, root)
}

fn memory_limits(slice: &Path, root: &Path) -> Result<Vec<CgroupMemoryLimit>, PlatformError> {
    let mut limits = Vec::new();
    for path in slice.ancestors().take_while(|path| path.starts_with(root)) {
        let max_path = path.join(MemoryControl::Max.file_name());
        let high_path = path.join(MemoryControl::High.file_name());
        let (max, high) = match (read(&max_path), read(&high_path)) {
            (Ok(max), Ok(high)) => (
                finite_limit(&max_path, &max)?,
                finite_limit(&high_path, &high)?,
            ),
            (Err(max), Err(high)) if missing(&max) && missing(&high) => {
                // The root and cgroups without a memory controller lack both
                // files. A vanished ancestor or incomplete sample is different.
                match fs::metadata(path) {
                    Ok(_) => match read(&path.join("memory.current")) {
                        Err(error) if missing(&error) => continue,
                        _ if path == root => continue,
                        _ => return Err(max),
                    },
                    Err(error) if path == slice && error.kind() == io::ErrorKind::NotFound => {
                        continue;
                    }
                    Err(error) => return Err(io_error(path, error)),
                }
            }
            (Err(error), _) | (_, Err(error)) => return Err(error),
        };
        let (control, limit_bytes) = match (max, high) {
            (Some(max), Some(high)) if high < max => (MemoryControl::High, high),
            (Some(max), _) => (MemoryControl::Max, max),
            (None, Some(high)) => (MemoryControl::High, high),
            (None, None) => continue,
        };
        limits.push(CgroupMemoryLimit {
            path: path.to_owned(),
            control,
            limit_bytes,
            current_bytes: number_required(&path.join("memory.current"))?,
        });
    }
    Ok(limits)
}

fn missing(error: &PlatformError) -> bool {
    matches!(error, PlatformError::Io { source, .. } if source.kind() == io::ErrorKind::NotFound)
}

fn finite_limit(path: &Path, value: &str) -> Result<Option<u64>, PlatformError> {
    match value.trim() {
        "max" => Ok(None),
        value => value
            .parse()
            .map(Some)
            .map_err(|_| other(format!("invalid memory limit in {}", path.display()))),
    }
}

/// Keep an open directory descriptor so changes to the namespace cannot redirect a write.
pub(crate) struct Dir {
    file: File,
    inode: u64,
}

impl Dir {
    pub(crate) fn open(path: &Path, inode: u64) -> Result<Self, PlatformError> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
            .map_err(|e| io_error(path, e))?;
        let opened = file.metadata().map_err(|e| io_error(path, e))?.ino();
        if opened != inode {
            return Err(other(format!(
                "placement_changed:inode: cgroup was replaced at {}",
                path.display()
            )));
        }
        Ok(Self { file, inode })
    }

    /// Open `path`, pin its directory by fd, and refuse when the inode at
    /// `path` changed between the initial stat, the open, or the re-stat
    /// (TOCTOU, D80). Writes through [`Dir::path`] afterwards cannot be
    /// redirected to a replacement directory; callers that need an explicit
    /// refusal when a replacement happened after this open re-check with
    /// [`Dir::verify_unchanged`] before writing.
    pub(crate) fn open_pinned(path: &Path) -> Result<Self, PlatformError> {
        let expected = inode(path)?;
        let dir = Self::open(path, expected)?;
        if inode(path)? != dir.inode {
            return Err(other(format!(
                "placement_changed:inode: cgroup was replaced at {}",
                path.display()
            )));
        }
        Ok(dir)
    }

    /// Refuse with `placement_changed:inode` when `path` no longer names
    /// the directory this handle pinned (it was replaced after the open).
    pub(crate) fn verify_unchanged(&self, path: &Path) -> Result<(), PlatformError> {
        let current = inode(path)?;
        if current != self.inode {
            return Err(other(format!(
                "placement_changed:inode: cgroup at {} was replaced (inode {current} != {})",
                path.display(),
                self.inode
            )));
        }
        Ok(())
    }

    pub(crate) fn inode(&self) -> u64 {
        self.inode
    }

    pub(crate) fn path(&self) -> PathBuf {
        Path::new("/proc/self/fd").join(self.file.as_raw_fd().to_string())
    }
}

pub(crate) fn inode(path: &Path) -> Result<u64, PlatformError> {
    Ok(fs::metadata(path).map_err(|e| io_error(path, e))?.ino())
}

pub(crate) fn move_process(group: &Path, pid: u32) -> Result<(), PlatformError> {
    write(&group.join("cgroup.procs"), pid.to_string(), false)
}

/// Inode of a cgroup given by its path relative to the cgroup root
/// (e.g. `/user.slice/.../agent-x.scope`); `None` when absent or invalid.
pub fn inode_of(group: &str) -> Option<u64> {
    inode(&absolute(group)?).ok()
}

/// Whether a cgroup (root-relative path) exists and is populated;
/// `None` when absent/unreadable, `Some(false)` when present but empty.
pub fn populated_of(group: &str) -> Option<bool> {
    let path = absolute(group)?;
    populated(&path).ok()
}

/// Fail-closed populated evidence (F9/D7): distinguish a genuinely
/// empty/absent cgroup (positive end evidence) from unreadable
/// evidence (must keep holding).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopulatedState {
    Populated,
    Empty,
    Absent,
    Unreadable,
}

pub fn populated_state_of(group: &str) -> PopulatedState {
    let Some(path) = absolute(group) else {
        return PopulatedState::Unreadable;
    };
    populated_state_at(&path)
}

fn populated_state_at(path: &Path) -> PopulatedState {
    match populated(path) {
        Ok(true) => PopulatedState::Populated,
        Ok(false) => PopulatedState::Empty,
        Err(PlatformError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            PopulatedState::Absent
        }
        Err(_) => PopulatedState::Unreadable,
    }
}

/// Standalone placement probe for `vivarium exec` (ARCH §2.1 step 4,
/// §2.6): returns the frozen diagnostic code that refuses the caller, or
/// `None` when Standalone placement may proceed. Checks, in order:
/// cgroup v2 unified, Windows binary, systemd user manager present, and
/// no finite ancestor limit the workload would escape by moving.
pub fn standalone_refusal_code(pid: u32, program: &str) -> Option<&'static str> {
    // F10 fail-closed: unreadable evidence or limits refuse with
    // domain_metrics_unavailable instead of failing open.
    let group = match procfs::evidence(pid) {
        Ok(Some(evidence)) => evidence.cgroup,
        _ => None,
    };
    refusal_from_parts(
        unified(),
        is_windows_program(program),
        systemd_user_present(),
        group.as_deref(),
        finite_ancestor_of(group.as_deref()),
    )
}

fn finite_ancestor_of(group: Option<&str>) -> Result<bool, ()> {
    let Some(group) = group else {
        return Err(());
    };
    finite_ancestor_at(Path::new(MOUNT), group)
}

fn finite_ancestor_at(root: &Path, group: &str) -> Result<bool, ()> {
    let rel = group.strip_prefix('/').unwrap_or(group);
    let slice_path = root.join(rel);
    match memory_limits(&slice_path, root) {
        Ok(limits) => Ok(!limits.is_empty()),
        Err(_) => Err(()),
    }
}

/// Pure refusal decision (F10): unknown/unreadable placement facts
/// refuse fail-closed instead of reading as "no refusal".
fn refusal_from_parts(
    unified: bool,
    windows: bool,
    systemd_user: bool,
    group: Option<&str>,
    finite_ancestor: Result<bool, ()>,
) -> Option<&'static str> {
    if !unified {
        return Some("cgroup_v1");
    }
    if windows {
        return Some("windows_binary");
    }
    if !systemd_user {
        return Some("no_systemd_user");
    }
    if group.is_none() {
        return Some("domain_metrics_unavailable");
    }
    match finite_ancestor {
        Ok(true) => Some("parent_limit_escape"),
        Ok(false) => None,
        Err(()) => Some("domain_metrics_unavailable"),
    }
}

fn systemd_user_present() -> bool {
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|value| !value.is_empty()) {
        return true;
    }
    Path::new("/run/user")
        .join(crate::uid().to_string())
        .join("bus")
        .exists()
}

/// A Windows executable reached through WSL interop: a path under
/// `/mnt/<drive>/`, or a readable file with an MZ/PE signature.
fn is_windows_program(program: &str) -> bool {
    let path = Path::new(program);
    let mut components = path.components();
    if matches!(components.next(), Some(Component::RootDir))
        && matches!(components.next(), Some(Component::Normal(mnt)) if mnt == "mnt")
        && matches!(components.next(), Some(Component::Normal(drive)) if drive.len() == 1)
        && matches!(components.next(), Some(Component::Normal(_)))
    {
        return true;
    }
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    use std::io::Read;
    let mut header = [0u8; 64];
    if file.read_exact(&mut header).is_err() || header[..2] != *b"MZ" {
        return false;
    }
    let pe_offset = u32::from_le_bytes(header[60..64].try_into().unwrap()) as u64;
    if pe_offset == 0 || pe_offset > 4096 {
        return false;
    }
    use std::io::{Seek, SeekFrom};
    let mut signature = [0u8; 4];
    file.seek(SeekFrom::Start(pe_offset)).is_ok()
        && file.read_exact(&mut signature).is_ok()
        && signature == *b"PE\0\0"
}

pub(crate) fn create_layout(
    scope: &Path,
    server: u32,
    pane: u32,
    limits: &Limits,
) -> Result<PathBuf, PlatformError> {
    let members = direct_pids(scope)?;
    if members != BTreeSet::from([server, pane]) {
        return Err(other(format!(
            "unexpected cgroup members before delegation: {members:?}"
        )));
    }
    let available = controllers(scope);
    if !available.contains("memory") {
        return Err(unavailable("delegated memory controller"));
    }
    if !available.contains("pids") {
        return Err(unavailable(
            "delegated pids controller for the tmux manager",
        ));
    }
    let manager = scope.join(MANAGER);
    mkdir(&manager)?;
    move_process(&manager, server)?;
    move_process(&manager, pane)?;

    for name in CONTROLLERS
        .into_iter()
        .filter(|name| available.contains(*name))
    {
        write(
            &scope.join("cgroup.subtree_control"),
            format!("+{name}"),
            false,
        )?;
    }
    // The existing pane can migrate out even while the manager is over its
    // PID limit. Once alone, the tmux server cannot fork additional panes,
    // windows or jobs, including commands received directly over its socket.
    apply_limits(
        &manager,
        &Limits {
            memory_max: Some(MANAGER_MEMORY_MAX),
            memory_swap_max: Some(0),
            pids_max: Some(1),
            ..Limits::default()
        },
    )?;
    let group = scope.join(WORKLOAD);
    let agent = group.join(AGENT);
    let builds = group.join(BUILDS);
    for path in [
        &group,
        &agent,
        &agent.join(PANE),
        &agent.join("tasks"),
        &agent.join(MAIN),
        &agent.join(CHILDREN),
        &builds,
    ] {
        mkdir(path)?;
    }
    write(&group.join("cgroup.subtree_control"), "+memory", false)?;
    write(&group.join("cgroup.subtree_control"), "+pids", false)?;
    write(&builds.join("cgroup.subtree_control"), "+memory", false)?;
    // Keep the pane, both task branches and builds under one OOM kill group.
    // The tmux server in the sibling manager cgroup retains the evidence.
    write(&group.join("memory.oom.group"), "1", false)?;
    if read(&group.join("memory.oom.group"))?.trim() != "1" {
        return Err(other("memory.oom.group read-back failed"));
    }
    apply_limits(&group, limits)?;
    move_process(&agent.join(PANE), pane)?;
    if number_required(&manager.join("pids.current"))? != 1
        || direct_pids(&manager)? != BTreeSet::from([server])
    {
        return Err(other("expected only the tmux server in the manager cgroup"));
    }
    Ok(group)
}

/// Place the forked child before exec. Keep both the directory identity and
/// the opened cgroup.procs pinned before entering the pre-exec closure.
pub fn place_build(command: &mut Command, build: &BuildCgroup) -> Result<(), PlatformError> {
    let workload = build
        .path
        .parent()
        .and_then(Path::parent)
        .filter(|path| path.file_name().is_some_and(|name| name == WORKLOAD))
        .ok_or_else(|| other("invalid build cgroup layout"))?;
    let parent = workload.join(BUILDS);
    if build.path.parent() != Some(parent.as_path()) {
        return Err(other("invalid build cgroup layout"));
    }
    let group = relative(workload)?;
    let evidence = procfs::evidence(std::process::id())?
        .ok_or_else(|| other("cannot verify the build launcher"))?;
    if !evidence
        .cgroup
        .is_some_and(|path| Path::new(&path).starts_with(&group))
    {
        return Err(other("build launcher is outside the owned workload"));
    }
    let name = build
        .path
        .file_name()
        .ok_or_else(|| other("invalid build cgroup name"))?;
    let parent = Dir::open(&parent, build.parent_inode)?;
    let dir = Dir::open(&parent.path().join(name), build.inode)?;
    let path = dir.path().join("cgroup.procs");
    let file = OpenOptions::new()
        .write(true)
        .open(&path)
        .map_err(|e| io_error(&path, e))?;
    // SAFETY: the closure calls only async-signal-safe write on the open fd.
    unsafe {
        command.pre_exec(move || {
            if libc::write(file.as_raw_fd(), b"0".as_ptr().cast(), 1) == 1 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        });
    }
    Ok(())
}

/// Read accounting and population from the inode registered for this build.
pub(crate) fn build_usage(build: &BuildCgroup) -> Result<BuildUsage, PlatformError> {
    let dir = match Dir::open(&build.path, build.inode) {
        Ok(dir) => dir,
        // The kernel only removes an empty cgroup. A stale inode is still an
        // error and must never be used for reading or cleanup.
        Err(PlatformError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            return Ok(BuildUsage::default());
        }
        Err(error) => return Err(error),
    };
    let path = dir.path();
    Ok(BuildUsage {
        populated: populated(&path)?,
        memory_current: number_required(&path.join("memory.current")).ok(),
        memory_peak: number_required(&path.join("memory.peak")).ok(),
        cpu_usage_usec: read(&path.join("cpu.stat"))
            .ok()
            .and_then(|text| keyed_u64(&text, "usage_usec")),
    })
}

pub(crate) fn remove_build(build: &BuildCgroup) -> Result<(), PlatformError> {
    let (Some(parent), Some(name)) = (build.path.parent(), build.path.file_name()) else {
        return Err(other("invalid build cgroup path"));
    };
    let result = (|| {
        let parent = Dir::open(parent, build.parent_inode)?;
        let path = parent.path().join(name);
        remove_empty(&path, build.inode)
    })();
    match result {
        Err(PlatformError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn remove_empty(path: &Path, inode: u64) -> Result<(), PlatformError> {
    let group = Dir::open(path, inode)?;
    let pinned = group.path();
    if populated(&pinned)? {
        return Err(io_error(path, io::Error::from_raw_os_error(libc::EBUSY)));
    }
    for item in fs::read_dir(&pinned).map_err(|e| io_error(&pinned, e))? {
        let item = item.map_err(|e| io_error(&pinned, e))?;
        if item
            .file_type()
            .map_err(|e| io_error(&item.path(), e))?
            .is_dir()
        {
            let child = item.path();
            let removed = self::inode(&child).and_then(|inode| remove_empty(&child, inode));
            match removed {
                Err(PlatformError::Io { source, .. })
                    if source.kind() == io::ErrorKind::NotFound => {}
                result => result?,
            }
        }
    }
    fs::remove_dir(path).map_err(|e| io_error(path, e))
}

fn mkdir(path: &Path) -> Result<(), PlatformError> {
    fs::create_dir(path).map_err(|e| io_error(path, e))
}

pub(crate) fn direct_pids(group: &Path) -> Result<BTreeSet<u32>, PlatformError> {
    let path = group.join("cgroup.procs");
    read(&path)?
        .split_whitespace()
        .map(|s| s.parse().map_err(|_| unavailable(path.display())))
        .collect()
}

pub(crate) fn members(group: &Path) -> Result<BTreeSet<u32>, PlatformError> {
    let mut found = BTreeSet::new();
    let mut pending = vec![group.to_owned()];
    while let Some(dir) = pending.pop() {
        match direct_pids(&dir) {
            Ok(pids) => found.extend(pids),
            Err(PlatformError::Io { source, .. })
                if dir != group && source.kind() == io::ErrorKind::NotFound =>
            {
                continue
            }
            Err(err) => return Err(err),
        }
        for entry in fs::read_dir(&dir).map_err(|e| io_error(&dir, e))? {
            let entry = entry.map_err(|e| io_error(&dir, e))?;
            if entry
                .file_type()
                .map_err(|e| io_error(&entry.path(), e))?
                .is_dir()
            {
                pending.push(entry.path());
            }
        }
    }
    Ok(found)
}

pub(crate) fn populated(group: &Path) -> Result<bool, PlatformError> {
    event(group, "populated").map(|value| value != 0)
}

pub(crate) fn event(group: &Path, key: &str) -> Result<u64, PlatformError> {
    let path = group.join("cgroup.events");
    keyed_u64(&read(&path)?, key).ok_or_else(|| unavailable(format!("{key} in {}", path.display())))
}

pub(crate) fn usage(group: &Path) -> Result<CgroupUsage, PlatformError> {
    let file = |name| fs::read_to_string(group.join(name)).ok();
    let number = |name| metric(file(name).and_then(|value| value.trim().parse().ok()));
    Ok(CgroupUsage {
        memory_current: number_required(&group.join("memory.current"))?,
        memory_peak: number("memory.peak"),
        swap_current: number("memory.swap.current"),
        cpu_usage_usec: metric(file("cpu.stat").and_then(|text| keyed_u64(&text, "usage_usec"))),
        pids: number("pids.current"),
        oom_kill: metric(file("memory.events").and_then(|text| keyed_u64(&text, "oom_kill"))),
        memory_pressure: metric(file("memory.pressure").and_then(|text| memory_psi(&text))),
    })
}

fn memory_psi(text: &str) -> Option<Psi> {
    let psi = procfs::parse_psi(text)?;
    psi.full.map(|_| psi)
}

pub(crate) fn number_required(path: &Path) -> Result<u64, PlatformError> {
    read(path)?
        .trim()
        .parse()
        .map_err(|_| unavailable(path.display()))
}

pub(crate) fn reclaim(group: &Path, bytes: u64) -> Result<u64, PlatformError> {
    if bytes == 0 {
        return Ok(0);
    }
    let current = group.join("memory.current");
    let before = number_required(&current)?;
    write(&group.join("memory.reclaim"), bytes.to_string(), false)?;
    Ok(before.saturating_sub(number_required(&current)?))
}

pub(crate) fn freeze(group: &Path, frozen: bool) -> Result<(), PlatformError> {
    let value = u64::from(frozen);
    write(&group.join("cgroup.freeze"), value.to_string(), false)?;
    let started = Instant::now();
    loop {
        if event(group, "frozen")? == value {
            return Ok(());
        }
        if started.elapsed() > Duration::from_secs(2) {
            return Err(other("cgroup did not reach the requested frozen state"));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Verify the kernel limits actually present in cgroup `dir` match
/// the requested values (D3 read-back). `None` fields are unchecked.
/// A knob left at `max` (unlimited) mismatches any requested cap.
pub fn limits_match(
    dir: &Path,
    memory_max: Option<u64>,
    memory_high: Option<u64>,
    memory_swap_max: Option<u64>,
    cpu_max: Option<(u64, u64)>,
    cpu_weight: Option<u32>,
) -> Result<(), PlatformError> {
    fn knob(dir: &Path, name: &str) -> Result<String, PlatformError> {
        Ok(read(&dir.join(name))?.trim().to_owned())
    }
    fn check_value(dir: &Path, name: &str, requested: Option<u64>) -> Result<(), PlatformError> {
        if let Some(requested) = requested {
            let actual = knob(dir, name)?;
            let parsed: Option<u64> = if actual == "max" {
                None
            } else {
                Some(actual.parse::<u64>().map_err(|_| {
                    other(format!(
                        "invalid {name} value {actual:?} in {}",
                        dir.display()
                    ))
                })?)
            };
            if parsed != Some(requested) {
                return Err(other(format!(
                    "{name} mismatch in {}: requested {requested}, kernel has {actual}",
                    dir.display()
                )));
            }
        }
        Ok(())
    }
    check_value(dir, "memory.max", memory_max)?;
    check_value(dir, "memory.high", memory_high)?;
    check_value(dir, "memory.swap.max", memory_swap_max)?;
    if let Some((quota, period)) = cpu_max {
        let actual = knob(dir, "cpu.max")?;
        let mut parts = actual.split_whitespace();
        let actual_quota = parts.next().unwrap_or_default();
        let actual_period = parts.next().unwrap_or_default();
        if actual_quota != quota.to_string() || actual_period != period.to_string() {
            return Err(other(format!(
                "cpu.max mismatch in {}: requested {quota} {period}, kernel has {actual}",
                dir.display()
            )));
        }
    }
    check_value(dir, "cpu.weight", cpu_weight.map(u64::from))?;
    Ok(())
}

/// Kill every process in the cgroup at `group` (absolute cgroup
/// path, validated) via `cgroup.kill`. An already-absent cgroup is
/// success (the end state stop is asked to confirm).
pub fn kill_cgroup(group: &str) -> Result<(), PlatformError> {
    let Some(dir) = absolute(group) else {
        return Err(other(format!("invalid cgroup path {group:?}")));
    };
    match write(&dir.join("cgroup.kill"), "1", false) {
        Ok(()) => Ok(()),
        Err(error) if missing(&error) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Format a cpu.max quota/period pair as a systemd `CPUQuota=`
/// percentage (D3/R1). systemd accepts at most two decimal places
/// (33.333% is rejected on 259; 33.33% reads back exact at period
/// 100000), so the value is rounded to hundredths of a percent;
/// kernel read-back compares exact and refuses on any residue.
pub fn cpu_quota_percent(quota: u64, period: u64) -> String {
    let scaled = (quota as u128 * 10_000 + (period as u128) / 2) / u128::from(period.max(1));
    let whole = scaled / 100;
    let frac = scaled % 100;
    if frac == 0 {
        format!("{whole}%")
    } else if frac % 10 == 0 {
        format!("{whole}.{}%", frac / 10)
    } else {
        format!("{whole}.{frac:02}%")
    }
}

pub(crate) fn apply_limits(group: &Path, limits: &Limits) -> Result<(), PlatformError> {
    if limits
        .cpu_weight
        .is_some_and(|value| !(1..=10_000).contains(&value))
        || limits
            .cpu_max
            .is_some_and(|(quota, period)| quota < 1_000 || !(1_000..=1_000_000).contains(&period))
    {
        return Err(other("invalid cgroup CPU limit"));
    }
    let page_size = procfs_page_size()?;
    let knobs = [
        (
            "cpu.weight",
            limits.cpu_weight.map(|v| v.to_string()),
            false,
        ),
        (
            "cpu.max",
            limits.cpu_max.map(|(q, p)| format!("{q} {p}")),
            false,
        ),
        ("pids.max", limits.pids_max.map(|v| v.to_string()), false),
        (
            "memory.swap.max",
            limits.memory_swap_max.map(|v| v.to_string()),
            true,
        ),
        (
            "memory.high",
            limits.memory_high.map(|v| v.to_string()),
            true,
        ),
        ("memory.max", limits.memory_max.map(|v| v.to_string()), true),
    ];
    let mut changes = Vec::new();
    for (knob, value, memory) in knobs {
        if let Some(value) = value {
            let path = group.join(knob);
            if knob == "memory.swap.max" && !path.exists() {
                // Kernels without swap accounting have no knob and no swap to cap.
                continue;
            }
            let before = read(&path)?.trim().to_owned();
            changes.push((path, value, memory, before));
        }
    }
    for (index, (path, value, memory, _)) in changes.iter().enumerate() {
        let result = write(path, value, *memory).and_then(|()| {
            let actual = read(path)?;
            let expected = if *memory {
                let bytes: u64 = value.parse().map_err(|_| other("invalid memory limit"))?;
                (bytes / page_size * page_size).to_string()
            } else {
                value.clone()
            };
            if actual.trim() == expected {
                Ok(())
            } else {
                Err(other(format!(
                    "{} read back {:?}, expected {expected}",
                    path.display(),
                    actual.trim()
                )))
            }
        });
        if let Err(err) = result {
            for (path, _, memory, before) in changes[..=index].iter().rev() {
                if let Err(rollback) = write(path, before, *memory) {
                    return Err(PlatformError::LimitRollback {
                        write: Box::new(err),
                        rollback: Box::new(rollback),
                    });
                }
            }
            return Err(err);
        }
    }
    Ok(())
}

pub(crate) fn procfs_page_size() -> Result<u64, PlatformError> {
    // SAFETY: sysconf with _SC_PAGESIZE has no caller-owned pointers.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    u64::try_from(size)
        .ok()
        .filter(|size| *size != 0)
        .ok_or_else(|| unavailable("page size"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use vivarium_core::admission::{Admission, AdmissionSample, MemoryBound};
    use vivarium_core::HostMemory;

    fn host() -> HostMemory {
        HostMemory {
            total: 16000,
            available: 7000,
            swap_total: 0,
            swap_free: 0,
        }
    }

    #[test]
    fn user_manager_group_truncation_matches_any_uid() {
        // Inside a user namespace the daemon euid is 0 while its
        // cgroup still sits under the host user@<uid>.service (D2).
        assert_eq!(
            truncate_user_manager_group(
                "/user.slice/user-1000.slice/user@1000.service/app.slice/a.scope"
            )
            .as_deref(),
            Some("/user.slice/user-1000.slice/user@1000.service")
        );
        assert_eq!(
            truncate_user_manager_group("/user.slice/user-0.slice/user@0.service/x.scope")
                .as_deref(),
            Some("/user.slice/user-0.slice/user@0.service")
        );
        assert_eq!(
            truncate_user_manager_group("/user.slice/user-1000.slice/x.scope"),
            None
        );
        assert_eq!(
            truncate_user_manager_group("/user@abc.service/x.scope"),
            None
        );
        assert_eq!(truncate_user_manager_group("/"), None);
    }

    #[test]
    fn paths_cannot_escape_cgroup_mount() {
        assert_eq!(
            absolute("/user.slice/unit.scope").unwrap(),
            Path::new(MOUNT).join("user.slice/unit.scope")
        );
        assert_eq!(absolute("/user.slice/../../etc"), None);
        assert_eq!(absolute("relative"), None);
    }

    #[test]
    fn slice_rel_path_applies_systemd_nesting() {
        assert_eq!(
            slice_rel_path("vivarium.slice").unwrap(),
            Path::new("vivarium.slice")
        );
        assert_eq!(
            slice_rel_path("vvtest-e2e-123.slice").unwrap(),
            Path::new("vvtest.slice")
                .join("vvtest-e2e.slice")
                .join("vvtest-e2e-123.slice")
        );
        assert_eq!(
            slice_under(Path::new("/mgr"), "a-b-c.slice").unwrap(),
            Path::new("/mgr/a.slice/a-b.slice/a-b-c.slice")
        );
        assert_eq!(
            slice_rel_path("vvtest-.probe.slice").unwrap(),
            Path::new("vvtest.slice").join("vvtest-.probe.slice")
        );
        assert_eq!(slice_rel_path("vvtest--x.slice"), None);
        assert_eq!(slice_rel_path("vvtest-.slice"), None);
        assert_eq!(slice_rel_path("../evil.slice"), None);
    }

    #[test]
    fn agent_scope_path_uses_manager_group_and_nesting() {
        let manager = "/user.slice/user-1000.slice/user@1000.service";
        assert_eq!(
            agent_scope_path_in(manager, "vvtest-e2e-123.slice", "agent-a1.scope").as_deref(),
            Some(
                "/user.slice/user-1000.slice/user@1000.service/vvtest.slice/vvtest-e2e.slice/vvtest-e2e-123.slice/agent-a1.scope"
            )
        );
        assert_eq!(
            agent_scope_path_in(manager, "vivarium.slice", "agent-a1.scope").as_deref(),
            Some("/user.slice/user-1000.slice/user@1000.service/vivarium.slice/agent-a1.scope")
        );
        assert_eq!(
            agent_scope_path_in(manager, "../evil.slice", "a.scope"),
            None
        );
        assert_eq!(
            agent_scope_path_in(manager, "vivarium.slice", "../evil.scope"),
            None
        );
        assert_eq!(agent_scope_path_in(manager, "a/b.slice", "a.scope"), None);
        assert_eq!(agent_scope_path_in(manager, "vivarium.slice", ""), None);
        assert_eq!(
            agent_scope_path_in("relative/path", "vivarium.slice", "a.scope"),
            None
        );
    }

    #[test]
    fn admission_limits_find_dashed_slice_on_fake_tree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let manager = root
            .join("user.slice")
            .join("user-1000.slice")
            .join("user@1000.service");
        let leaf = slice_under(&manager, "vvtest-e2e-1.slice").unwrap();
        for path in [&manager, &leaf] {
            fs::create_dir_all(path).unwrap();
        }
        // Intermediate nested parents exist on a real hierarchy.
        fs::create_dir_all(manager.join("vvtest.slice").join("vvtest-e2e.slice")).unwrap();
        for path in [
            manager.clone(),
            manager.join("vvtest.slice"),
            manager.join("vvtest.slice").join("vvtest-e2e.slice"),
        ] {
            fs::write(path.join("memory.max"), "max").unwrap();
            fs::write(path.join("memory.high"), "max").unwrap();
            fs::write(path.join("memory.current"), "0").unwrap();
        }
        fs::write(leaf.join("memory.max"), "536870912").unwrap();
        fs::write(leaf.join("memory.high"), "max").unwrap();
        fs::write(leaf.join("memory.current"), "1024").unwrap();
        let limits = admission_memory_limits_at(&manager, "vvtest-e2e-1.slice", root).unwrap();
        let slice_limit = limits
            .iter()
            .find(|limit| limit.path == leaf && limit.control == MemoryControl::Max)
            .expect("dashed slice memory.max is found via the nested path");
        assert_eq!(slice_limit.remaining_bytes(), 536_870_912 - 1024);
        // Flat join would have missed the slice entirely (the bypass).
        assert!(manager.join("vvtest-e2e-1.slice") != leaf);
    }

    #[test]
    fn requires_full_for_memory_pressure() {
        assert!(memory_psi("some avg10=1 avg60=2 avg300=3 total=4").is_none());
    }

    #[test]
    fn walks_from_slice_to_root_for_both_admission_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cgroup2");
        let user = root.join("user.slice");
        let manager = user.join("user.service");
        let slice = manager.join(VIVARIUM_SLICE);
        fs::create_dir_all(&slice).unwrap();
        for (path, max, high, current) in [
            (&slice, "4000", "5000", "0"),
            (&manager, "max", "max", "1900"),
            (&user, "12000", "10000", "8000"),
            (&root, "12000", "max", "9000"),
        ] {
            fs::write(path.join("memory.max"), max).unwrap();
            fs::write(path.join("memory.high"), high).unwrap();
            fs::write(path.join("memory.current"), current).unwrap();
        }
        let admission = Admission::new(Default::default());
        let report = || {
            let sample = AdmissionSample::from_cgroup(host(), memory_limits(&slice, &root));
            admission.check_memory(&sample, None).into_bounds()
        };
        let sample = report();
        let MemoryBound::Cgroup(limit) = sample.available.bound else {
            panic!("expected cgroup bound for available memory");
        };
        assert_eq!(limit.path, user);
        assert_eq!(limit.control, MemoryControl::High);
        assert_eq!(sample.available.bytes, 2000);
        let MemoryBound::Cgroup(limit) = sample.total.bound else {
            panic!("expected cgroup bound for total memory");
        };
        assert_eq!(limit.path, user);
        assert_eq!(limit.control, MemoryControl::High);
        assert_eq!(sample.total.bytes, 10000);

        fs::write(user.join("memory.high"), "max").unwrap();
        let sample = report();
        let MemoryBound::Cgroup(limit) = sample.available.bound else {
            panic!("expected cgroup bound for available memory");
        };
        assert_eq!(limit.path, root);
        assert_eq!(limit.control, MemoryControl::Max);
        assert_eq!(sample.available.bytes, 3000);

        fs::write(user.join("memory.high"), "7500").unwrap();
        assert_eq!(report().available.bytes, -500);
        fs::remove_file(user.join("memory.current")).unwrap();
        fs::create_dir(user.join("memory.current")).unwrap();
        let sample = report();
        assert_eq!(sample.available.bound, MemoryBound::MemAvailable);
        assert_eq!(sample.available.bytes, 7000);
        assert_eq!(sample.total.bound, MemoryBound::MemTotal);
        assert_eq!(sample.total.bytes, 16000);
        assert!(sample
            .cgroup_fallback_reason
            .unwrap()
            .contains("memory.current"));

        fs::write(user.join("memory.high"), "broken").unwrap();
        assert!(report()
            .cgroup_fallback_reason
            .unwrap()
            .contains("memory.high"));
        fs::remove_file(user.join("memory.high")).unwrap();
        assert!(report()
            .cgroup_fallback_reason
            .unwrap()
            .contains("memory.high"));
    }

    #[test]
    fn unlimited_ancestors_without_an_active_slice_have_no_bound() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let manager = root.join("user.service");
        fs::create_dir(&manager).unwrap();
        fs::write(manager.join("memory.max"), "max").unwrap();
        fs::write(manager.join("memory.high"), "max").unwrap();
        let slice = manager.join(VIVARIUM_SLICE);
        assert!(memory_limits(&slice, root).unwrap().is_empty());
        let sample = AdmissionSample::from_cgroup(host(), memory_limits(&slice, root));
        assert_eq!(sample.total_limit_bytes(), 16000);
        assert_eq!(sample.min_available_bytes(), 7000);
        assert!(sample.cgroup_fallback_reason.is_none());
        fs::write(manager.join("memory.high"), "1000").unwrap();
        fs::write(manager.join("memory.current"), "250").unwrap();
        let limits = memory_limits(&slice, root).unwrap();
        let [limit] = limits.as_slice() else {
            panic!("expected one limited ancestor");
        };
        assert_eq!(limit.path, manager);
        assert_eq!(limit.remaining_bytes(), 750);
    }

    #[test]
    fn finite_ancestor_at_detects_limits_and_refuses_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let user = root.join("user.slice");
        let leaf = user.join("user-1000.slice").join("app.scope");
        fs::create_dir_all(&leaf).unwrap();
        for dir in [&user, leaf.parent().unwrap(), &leaf] {
            fs::write(dir.join("memory.max"), "max").unwrap();
            fs::write(dir.join("memory.high"), "max").unwrap();
            fs::write(dir.join("memory.current"), "0").unwrap();
        }
        assert_eq!(
            finite_ancestor_at(root, "/user.slice/user-1000.slice/app.scope"),
            Ok(false)
        );
        fs::write(user.join("memory.max"), "1000").unwrap();
        assert_eq!(
            finite_ancestor_at(root, "/user.slice/user-1000.slice/app.scope"),
            Ok(true)
        );
        // Restored from the pre-exec3a walk test: a finite memory.high
        // on the leaf itself counts, resetting it to max clears it, and
        // the cgroup root has no finite ancestor.
        fs::write(user.join("memory.max"), "max").unwrap();
        fs::write(leaf.join("memory.high"), "500").unwrap();
        assert_eq!(
            finite_ancestor_at(root, "/user.slice/user-1000.slice/app.scope"),
            Ok(true)
        );
        fs::write(leaf.join("memory.high"), "max").unwrap();
        assert_eq!(
            finite_ancestor_at(root, "/user.slice/user-1000.slice/app.scope"),
            Ok(false)
        );
        assert_eq!(finite_ancestor_at(root, "/"), Ok(false));
        // Unreadable limit file: fail closed (Err), never "not finite".
        use std::os::unix::fs::PermissionsExt;
        fs::write(user.join("memory.max"), "1000").unwrap();
        fs::set_permissions(user.join("memory.max"), fs::Permissions::from_mode(0o000)).unwrap();
        assert_eq!(
            finite_ancestor_at(root, "/user.slice/user-1000.slice/app.scope"),
            Err(())
        );
        fs::set_permissions(user.join("memory.max"), fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[test]
    fn refusal_from_parts_fails_closed_on_unknown_facts() {
        let ok =
            |finite| refusal_from_parts(true, false, true, Some("/user.slice/app.scope"), finite);
        assert_eq!(ok(Ok(false)), None);
        assert_eq!(ok(Ok(true)), Some("parent_limit_escape"));
        assert_eq!(ok(Err(())), Some("domain_metrics_unavailable"));
        // No cgroup evidence at all: never fail open.
        assert_eq!(
            refusal_from_parts(true, false, true, None, Err(())),
            Some("domain_metrics_unavailable")
        );
        assert_eq!(
            refusal_from_parts(false, false, true, Some("/x"), Ok(false)),
            Some("cgroup_v1")
        );
        assert_eq!(
            refusal_from_parts(true, true, true, Some("/x"), Ok(false)),
            Some("windows_binary")
        );
        assert_eq!(
            refusal_from_parts(true, false, false, Some("/x"), Ok(false)),
            Some("no_systemd_user")
        );
    }

    #[test]
    fn populated_state_distinguishes_empty_absent_and_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let group = dir.path().join("g.scope");
        fs::create_dir_all(&group).unwrap();
        assert_eq!(populated_state_at(&group), PopulatedState::Absent);
        fs::write(group.join("cgroup.events"), "populated 0\n").unwrap();
        assert_eq!(populated_state_at(&group), PopulatedState::Empty);
        fs::write(group.join("cgroup.events"), "populated 1\n").unwrap();
        assert_eq!(populated_state_at(&group), PopulatedState::Populated);
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            group.join("cgroup.events"),
            fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        assert_eq!(populated_state_at(&group), PopulatedState::Unreadable);
        fs::set_permissions(
            group.join("cgroup.events"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
    }

    #[test]
    fn windows_program_detection_covers_mnt_and_pe() {
        assert!(is_windows_program("/mnt/c/Windows/System32/cmd.exe"));
        assert!(is_windows_program("/mnt/d/tools/x.exe"));
        assert!(!is_windows_program("/mnt/tools/x.exe"));
        assert!(!is_windows_program("/usr/bin/cat"));
        let dir = tempfile::tempdir().unwrap();
        let pe = dir.path().join("fake.exe");
        let mut bytes = vec![0u8; 128];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[60..64].copy_from_slice(&64u32.to_le_bytes());
        bytes[64..68].copy_from_slice(b"PE\0\0");
        fs::write(&pe, &bytes).unwrap();
        assert!(is_windows_program(pe.to_str().unwrap()));
        let elf = dir.path().join("fake-elf");
        fs::write(&elf, b"\x7fELF not a windows binary at all here").unwrap();
        assert!(!is_windows_program(elf.to_str().unwrap()));
    }

    #[test]
    fn limits_match_verifies_kernel_values() {
        let dir = tempfile::tempdir().unwrap();
        let group = dir.path();
        for (name, value) in [
            ("memory.max", "805306368"),
            ("memory.high", "805306368"),
            ("cpu.max", "50000 100000"),
            ("cpu.weight", "100"),
        ] {
            fs::write(group.join(name), format!("{value}\n")).unwrap();
        }
        limits_match(
            group,
            Some(805_306_368),
            Some(805_306_368),
            None,
            Some((50_000, 100_000)),
            Some(100),
        )
        .unwrap();
        // No requested limits always matches.
        limits_match(group, None, None, None, None, None).unwrap();
        // Mismatches: wrong bytes, unlimited kernel value, wrong cpu.
        assert!(limits_match(group, Some(1024), None, None, None, None).is_err());
        fs::write(group.join("memory.max"), "max\n").unwrap();
        assert!(limits_match(group, Some(805_306_368), None, None, None, None).is_err());
        assert!(limits_match(group, None, None, None, Some((60_000, 100_000)), None).is_err());
        assert!(limits_match(group, None, None, None, None, Some(200)).is_err());
    }
}

#[test]
#[ignore = "real-cgroup: creates a real vvtest-* scope; run --ignored under memgate inside a vvtest scope"]
fn kill_cgroup_ends_scope_processes_only() {
    let slice_name = format!("vvtest-d123-kill-{}.slice", std::process::id());
    let created = std::process::Command::new("busctl")
        .args([
            "--user",
            "call",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "StartTransientUnit",
            "ssa(sv)a(sa(sv))",
            &slice_name,
            "fail",
            "2",
            "MemoryMax",
            "t",
            "1073741824",
            "MemorySwapMax",
            "t",
            "0",
            "0",
        ])
        .status()
        .unwrap();
    assert!(created.success(), "create transient slice {slice_name}");
    struct SliceCleanup(String);
    impl Drop for SliceCleanup {
        fn drop(&mut self) {
            let _ = std::process::Command::new("systemctl")
                .args(["--user", "stop", &self.0])
                .status();
        }
    }
    let _cleanup = SliceCleanup(slice_name.clone());
    // Decoy outside the scope cgroup must survive.
    let mut decoy = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let scope_pid = {
        let mut cmd = std::process::Command::new("systemd-run");
        cmd.args([
            "--user",
            "--quiet",
            "--collect",
            "--scope",
            &format!("--slice={slice_name}"),
            "--unit=vvtest-d123-kill.scope",
            "--",
            "sleep",
            "30",
        ]);
        let mut scope_child = cmd.spawn().unwrap();
        // Locate the scope pid from its cgroup.procs.
        let manager = user_manager_group().expect("user manager group");
        let manager_path = Path::new(MOUNT).join(manager.trim_start_matches('/'));
        let slice_dir = slice_under(&manager_path, &slice_name).expect("slice dir");
        let scope_dir = slice_dir.join("vvtest-d123-kill.scope");
        let mut pid = None;
        for _ in 0..50 {
            if let Ok(procs) = fs::read_to_string(scope_dir.join("cgroup.procs")) {
                if let Some(first) = procs.split_whitespace().next() {
                    pid = first.parse::<u32>().ok();
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let pid = pid.expect("scope pid");
        assert!(
            scope_child.try_wait().unwrap().is_none(),
            "scope still starting"
        );
        let rel = format!(
            "{}/{}/vvtest-d123-kill.scope",
            manager,
            slice_under(Path::new(""), &slice_name)
                .map(|p| p.display().to_string())
                .unwrap_or_default()
                .trim_start_matches('/')
        );
        (pid, rel, scope_child)
    };
    let (pid, rel, _scope_child) = scope_pid;
    assert_eq!(
        unsafe { libc::kill(pid as i32, 0) },
        0,
        "scope process alive before kill"
    );
    kill_cgroup(&rel).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut gone = false;
    while Instant::now() < deadline {
        // Gone = reaped, or killed-but-zombie (parent has not reaped
        // yet); the cgroup.kill SIGKILL is the kill under test.
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
        if status.is_empty()
            || status
                .lines()
                .any(|line| line.starts_with("State:") && line.contains('Z'))
        {
            gone = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(gone, "scope process {pid} must die from cgroup.kill");
    assert!(
        decoy.try_wait().unwrap().is_none(),
        "decoy outside the scope cgroup must survive"
    );
    decoy.kill().unwrap();
    let _ = decoy.wait();
}

#[test]
fn cpu_quota_percent_formats_systemd_percentages() {
    assert_eq!(cpu_quota_percent(50_000, 100_000), "50%");
    assert_eq!(cpu_quota_percent(100_000, 100_000), "100%");
    assert_eq!(cpu_quota_percent(150_000, 100_000), "150%");
    assert_eq!(cpu_quota_percent(200_000, 100_000), "200%");
    assert_eq!(cpu_quota_percent(300_000, 100_000), "300%");
    assert_eq!(cpu_quota_percent(33_330, 100_000), "33.33%");
    assert_eq!(cpu_quota_percent(33_333, 100_000), "33.33%");
    assert_eq!(cpu_quota_percent(1_000, 1_000_000), "0.1%");
}

#[test]
#[ignore = "real-cgroup: creates real vvtest-* scopes with CPU/memory properties; run --ignored under memgate inside a vvtest scope"]
fn cpu_and_swap_properties_read_back_real_cgroup() {
    let slice_name = format!("vvtest-d123-cpu-{}.slice", std::process::id());
    let created = std::process::Command::new("busctl")
        .args([
            "--user",
            "call",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "StartTransientUnit",
            "ssa(sv)a(sa(sv))",
            &slice_name,
            "fail",
            "2",
            "MemoryMax",
            "t",
            "1073741824",
            "MemorySwapMax",
            "t",
            "0",
            "0",
        ])
        .status()
        .unwrap();
    assert!(created.success(), "create transient slice {slice_name}");
    struct SliceCleanup(String);
    impl Drop for SliceCleanup {
        fn drop(&mut self) {
            let _ = std::process::Command::new("systemctl")
                .args(["--user", "stop", &self.0])
                .status();
        }
    }
    let _cleanup = SliceCleanup(slice_name.clone());
    let manager = user_manager_group().expect("user manager group");
    let slice_dir = slice_under(
        &Path::new(MOUNT).join(manager.trim_start_matches('/')),
        &slice_name,
    )
    .expect("slice dir");
    for (unit_suffix, percent, quota) in [
        ("50pct", "50%", 50_000u64),
        ("100pct", "100%", 100_000),
        ("150pct", "150%", 150_000),
        ("200pct", "200%", 200_000),
        ("300pct", "300%", 300_000),
    ] {
        let unit = format!("vvtest-d123-{unit_suffix}.scope");
        let mut child = std::process::Command::new("systemd-run")
            .args([
                "--user",
                "--quiet",
                "--collect",
                "--scope",
                &format!("--slice={slice_name}"),
                &format!("--unit={unit}"),
                &format!("--property=CPUQuota={percent}"),
                "--property=CPUQuotaPeriodSec=100000us",
                "--property=MemoryMax=67108864",
                "--property=MemorySwapMax=0",
                "--",
                "sleep",
                "10",
            ])
            .spawn()
            .unwrap();
        let dir = slice_dir.join(&unit);
        let mut cpu_max = String::new();
        for _ in 0..50 {
            cpu_max = fs::read_to_string(dir.join("cpu.max")).unwrap_or_default();
            if !cpu_max.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(cpu_max.trim(), format!("{quota} 100000"), "unit {unit}");
        limits_match(
            &dir,
            Some(67_108_864),
            None,
            Some(0),
            Some((quota, 100_000)),
            None,
        )
        .unwrap_or_else(|err| panic!("limits_match failed for {unit}: {err}"));
        let _ = std::process::Command::new("systemctl")
            .args(["--user", "stop", &unit])
            .status();
        let _ = child.wait();
    }
}
