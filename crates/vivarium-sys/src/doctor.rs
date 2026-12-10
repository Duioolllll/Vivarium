//! Read-only host capability detection.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use vivarium_core::{admission::AdmissionSample, Capabilities, Metric, PlatformError, PsiResource};

use crate::{cgroup, procfs, run_bounded, SYSTEMD_TIMEOUT};

pub fn detect() -> Capabilities {
    detect_with_group().0
}

pub fn report() -> (Capabilities, Result<AdmissionSample, PlatformError>) {
    report_with_timeout(SYSTEMD_TIMEOUT)
}

/// [`report`] with an explicit slice name (D93).
pub fn report_with_slice(slice: &str) -> (Capabilities, Result<AdmissionSample, PlatformError>) {
    report_with_timeout_and_slice(SYSTEMD_TIMEOUT, slice)
}

/// Read the same host report with a shorter per-command probe deadline.
pub fn report_with_timeout(
    timeout: std::time::Duration,
) -> (Capabilities, Result<AdmissionSample, PlatformError>) {
    report_with_timeout_and_slice(timeout, cgroup::VIVARIUM_SLICE)
}

/// As [`report_with_timeout`] with an explicit slice name (D93).
pub fn report_with_timeout_and_slice(
    timeout: std::time::Duration,
    slice: &str,
) -> (Capabilities, Result<AdmissionSample, PlatformError>) {
    let (caps, group) = detect_with_group_timeout(timeout);
    let sample = procfs::host_memory().map(|host| {
        AdmissionSample::from_cgroup(
            host,
            cgroup::admission_memory_limits(group.as_deref(), slice),
        )
    });
    (caps, sample)
}

pub(crate) fn detect_with_group() -> (Capabilities, Option<PathBuf>) {
    detect_with_group_timeout(SYSTEMD_TIMEOUT)
}

fn detect_with_group_timeout(timeout: std::time::Duration) -> (Capabilities, Option<PathBuf>) {
    let cgroup2 = cgroup::unified();
    let mut capabilities = Capabilities {
        cgroup2,
        psi: matches!(procfs::host_psi(PsiResource::Memory), Metric::Value(_)),
        swap: procfs::host_memory().is_ok_and(|memory| memory.swap_total > 0),
        ..Capabilities::default()
    };
    if !cgroup2 || !fs::read_to_string("/proc/1/comm").is_ok_and(|name| name.trim() == "systemd") {
        return (capabilities, None);
    }
    let manager = run_bounded(
        Command::new("systemctl").args(["--user", "is-system-running"]),
        timeout,
    );
    if !manager.is_ok_and(|result| {
        matches!(
            String::from_utf8_lossy(&result.stdout).trim(),
            "running" | "degraded"
        )
    }) {
        return (capabilities, None);
    }
    let result = run_bounded(
        Command::new("systemctl").args(["--user", "show", "-p", "ControlGroup", "--value"]),
        timeout,
    );
    let Some(group) = result
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| cgroup::absolute(String::from_utf8_lossy(&out.stdout).trim()))
    else {
        return (capabilities, None);
    };
    if group == Path::new(cgroup::MOUNT)
        || !fs::metadata(&group).is_ok_and(|metadata| metadata.uid() == crate::uid())
    {
        return (capabilities, None);
    }

    let controllers = cgroup::controllers(&group);
    capabilities.delegated_memory = controllers.contains("memory");
    // Per-agent controls use the measured/limited memory hierarchy.
    if capabilities.delegated_memory {
        capabilities.delegated_pids = controllers.contains("pids");
        capabilities.delegated_cpu = controllers.contains("cpu");
        capabilities.delegated_io = controllers.contains("io");
        capabilities.memory_reclaim = group.join("memory.reclaim").is_file();
        capabilities.cgroup_freeze = group.join("cgroup.freeze").is_file();
        capabilities.cgroup_kill = group.join("cgroup.kill").is_file();
    }
    (capabilities, Some(group))
}

pub(crate) fn fallback(mut caps: Capabilities) -> Capabilities {
    caps.delegated_memory = false;
    caps.delegated_pids = false;
    caps.delegated_cpu = false;
    caps.delegated_io = false;
    caps.memory_reclaim = false;
    caps.cgroup_freeze = false;
    caps.cgroup_kill = false;
    caps
}
