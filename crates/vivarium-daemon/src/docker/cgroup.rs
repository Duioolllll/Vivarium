//! Locate a container's cgroup + populated check (cgroupfs reads).

use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::RELEASED_RETENTION_SECS;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ContainerCgroup {
    pub(super) path: PathBuf,
    pub(super) parent_identity: (u64, u64),
    pub(super) boot_id: String,
}

impl ContainerCgroup {
    pub(super) fn observe(path: PathBuf) -> Option<Self> {
        let parent_identity = Self::parent_identity(&path)?;
        if !path.join("cgroup.events").is_file()
            || Self::parent_identity(&path) != Some(parent_identity)
        {
            return None;
        }
        Some(Self {
            path,
            parent_identity,
            boot_id: fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?,
        })
    }

    fn parent_identity(path: &Path) -> Option<(u64, u64)> {
        let metadata = fs::symlink_metadata(path.parent()?).ok()?;
        metadata
            .is_dir()
            .then_some((metadata.dev(), metadata.ino()))
    }

    pub(super) fn still_present(&self) -> bool {
        fs::read_to_string("/proc/sys/kernel/random/boot_id").is_ok_and(|id| id == self.boot_id)
            && Self::parent_identity(&self.path) == Some(self.parent_identity)
            && fs::symlink_metadata(&self.path).is_ok_and(|metadata| metadata.is_dir())
    }

    pub(super) fn verified_absent(&self) -> bool {
        // Losing or replacing the observed root does not prove its container exited.
        fs::read_to_string("/proc/sys/kernel/random/boot_id").is_ok_and(|id| id == self.boot_id)
            && Self::parent_identity(&self.path) == Some(self.parent_identity)
            && fs::symlink_metadata(&self.path)
                .is_err_and(|error| error.kind() == ErrorKind::NotFound)
            && Self::parent_identity(&self.path) == Some(self.parent_identity)
    }
}

pub(super) enum CgroupProbe {
    Present(PathBuf),
    Absent,
    Unknown,
}

pub(super) fn container_id(key: &str) -> &str {
    key.rsplit_once(':').map_or(key, |(_, id)| id)
}

pub(super) fn probe_cgroup(root: &Path, id: &str) -> CgroupProbe {
    if id.len() != 64 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return CgroupProbe::Unknown;
    }
    let mut result = CgroupProbe::Absent;
    for path in [
        root.join("system.slice").join(format!("docker-{id}.scope")),
        root.join("docker").join(id),
    ] {
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() => return CgroupProbe::Present(path),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            _ => result = CgroupProbe::Unknown,
        }
    }
    result
}

// An empty cgroup directory can outlive its container (for example after
// `docker rm`), so presence alone is not evidence that it still runs
// anything. Only `populated 1` in `cgroup.events` is; an unreadable or
// unpopulated file counts as not populated.
/// `Some(true)` populated, `Some(false)` readable-but-empty,
/// `None` unreadable (F9: unreadable evidence keeps holding, D7).
pub(super) fn cgroup_populated(path: &Path) -> Option<bool> {
    let events = fs::read_to_string(path.join("cgroup.events")).ok()?;
    for line in events.lines() {
        let mut fields = line.split_whitespace();
        if fields.next() == Some("populated") {
            return Some(fields.next() == Some("1"));
        }
    }
    Some(false)
}

pub(super) fn released_expired(released_at: Option<i64>, now: i64) -> bool {
    released_at
        .is_some_and(|released_at| now.saturating_sub(released_at) >= RELEASED_RETENTION_SECS)
}
