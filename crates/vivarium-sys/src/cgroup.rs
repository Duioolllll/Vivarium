//! cgroup v2 control and accounting within a Vivarium-owned scope.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};
use vivarium_core::{CgroupUsage, Limits, PlatformError, Psi};

use crate::procfs::{self, keyed_u64, metric};
use crate::{io_error, other, unavailable};

pub const MOUNT: &str = "/sys/fs/cgroup";
pub(crate) const WORKLOAD: &str = "workload";
pub(crate) const PANE: &str = "pane";
pub(crate) const MAIN: &str = "tasks/main";
pub(crate) const CHILDREN: &str = "tasks/children";
pub(crate) const CONTROLLERS: [&str; 4] = ["memory", "pids", "cpu", "io"];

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

pub(crate) fn absolute(group: &str) -> Option<PathBuf> {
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

/// Keep an open directory descriptor so changes to the namespace cannot redirect a write.
pub(crate) struct Dir {
    file: File,
}

impl Dir {
    pub(crate) fn open(path: &Path, inode: u64) -> Result<Self, PlatformError> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
            .map_err(|e| io_error(path, e))?;
        if file.metadata().map_err(|e| io_error(path, e))?.ino() != inode {
            return Err(other(format!("cgroup was replaced at {}", path.display())));
        }
        Ok(Self { file })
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
    let manager = scope.join("manager");
    mkdir(&manager)?;
    move_process(&manager, server)?;
    move_process(&manager, pane)?;

    let available = controllers(scope);
    if !available.contains("memory") {
        return Err(unavailable("delegated memory controller"));
    }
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
    let group = scope.join(WORKLOAD);
    for path in [
        &group,
        &group.join(PANE),
        &group.join("tasks"),
        &group.join(MAIN),
        &group.join(CHILDREN),
    ] {
        mkdir(path)?;
    }
    write(&group.join("memory.oom.group"), "1", false)?;
    if read(&group.join("memory.oom.group"))?.trim() != "1" {
        return Err(other("memory.oom.group read-back failed"));
    }
    apply_limits(&group, limits)?;
    move_process(&group.join(PANE), pane)?;
    Ok(group)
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

fn number_required(path: &Path) -> Result<u64, PlatformError> {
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
    match write(&group.join("memory.reclaim"), bytes.to_string(), false) {
        Ok(()) => {}
        Err(PlatformError::Io { source, .. }) if source.kind() == io::ErrorKind::WouldBlock => {}
        Err(err) => return Err(err),
    }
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
                    return Err(other(format!("{err}; limit rollback failed: {rollback}")));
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
    fn requires_full_for_memory_pressure() {
        assert!(memory_psi("some avg10=1 avg60=2 avg300=3 total=4").is_none());
    }
}
