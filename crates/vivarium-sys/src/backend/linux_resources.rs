//! `ResourceDomainBackend` for Linux plus the pinned cgroup helpers
//! the other Linux trait impls share through the parent module.

use std::fs;
use std::path::{Path, PathBuf};

use vivarium_core::admission::MemoryControl;
use vivarium_core::{HostMemory, Limits, MemoryEvents, Metric, PlatformError, Psi, PsiResource};

use crate::{cgroup, io_error, other, procfs, unavailable};

use super::{
    AdmissionDomainSnapshot, BackendCapabilities, CreateDomainRequest, DomainId, DomainLimits,
    DomainPressureSample, DomainUsage, EffectiveLimits, KillOutcome, LinuxBackend, PressureKind,
    ResourceDomainBackend,
};

pub(super) fn limits_to_core(limits: &DomainLimits) -> Limits {
    Limits {
        memory_high: limits.memory_high_bytes,
        memory_max: limits.memory_max_bytes,
        memory_swap_max: limits.memory_swap_max_bytes,
        pids_max: limits.pids_max,
        cpu_weight: limits.cpu_weight,
        cpu_max: limits.cpu_max,
    }
}

pub(super) fn finite(text: &str) -> Option<u64> {
    match text.trim() {
        "max" => None,
        value => value.parse().ok(),
    }
}

pub(super) fn read_core_limits(abs: &Path) -> Result<DomainLimits, PlatformError> {
    // Absent knob file (controller inactive) reads as unset; any other
    // read failure or unparseable content is an Err, never silently
    // merged into None (= unlimited) (item 4).
    fn read_knob(abs: &Path, name: &str) -> Result<Option<String>, PlatformError> {
        match fs::read_to_string(abs.join(name)) {
            Ok(text) => Ok(Some(text)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io_error(&abs.join(name), error)),
        }
    }
    fn finite_knob(abs: &Path, name: &str) -> Result<Option<u64>, PlatformError> {
        match read_knob(abs, name)? {
            None => Ok(None),
            Some(text) => match text.trim() {
                "max" => Ok(None),
                value => value
                    .parse()
                    .map(Some)
                    .map_err(|_| other(format!("{name} has invalid value {value:?}"))),
            },
        }
    }
    let cpu_max = match read_knob(abs, "cpu.max")? {
        None => None,
        Some(text) => {
            let mut parts = text.split_whitespace();
            let quota = parts.next().ok_or_else(|| other("cpu.max is empty"))?;
            let period: u64 = parts
                .next()
                .ok_or_else(|| other("cpu.max has no period"))?
                .parse()
                .map_err(|_| other("cpu.max period is invalid"))?;
            if quota == "max" {
                None
            } else {
                let quota: u64 = quota
                    .parse()
                    .map_err(|_| other("cpu.max quota is invalid"))?;
                Some((quota, period))
            }
        }
    };
    let cpu_weight = match read_knob(abs, "cpu.weight")? {
        None => None,
        Some(text) => Some(
            text.trim()
                .parse()
                .map_err(|_| other(format!("cpu.weight is invalid: {:?}", text.trim())))?,
        ),
    };
    Ok(DomainLimits {
        memory_high_bytes: finite_knob(abs, "memory.high")?,
        memory_max_bytes: finite_knob(abs, "memory.max")?,
        memory_swap_max_bytes: finite_knob(abs, "memory.swap.max")?,
        cpu_max,
        cpu_weight,
        pids_max: finite_knob(abs, "pids.max")?,
    })
}

pub(super) fn domain_abs(domain: &DomainId) -> Result<PathBuf, PlatformError> {
    cgroup::absolute(domain.as_str())
        .ok_or_else(|| other(format!("invalid domain id {}", domain.as_str())))
}

// ---------------------------------------------------------------------------
// Dirfd-pinned domain operations (TOCTOU, D80; PM review deviation 9).
//
// Every trait-level Linux operation that writes or kills opens the domain
// with `cgroup::Dir::open_pinned` (stat + fd open + inode re-check, the
// same pinning the v0.1 record paths use) and performs the write through
// the pinned `/proc/self/fd/<dirfd>` path, after `verify_unchanged`
// refuses with `placement_changed:inode` when the directory at the domain
// path was replaced after the open. A replacement therefore can never
// redirect a write/kill to the new directory. Pure reads (usage,
// pressure_sample, is_populated, domain_pids) stay path-based: a stale
// read there cannot lead to a write or kill within the same operation.

pub(super) fn pinned_domain(abs: &Path) -> Result<cgroup::Dir, PlatformError> {
    cgroup::Dir::open_pinned(abs)
}

pub(super) fn is_placement_changed(err: &PlatformError) -> bool {
    err.to_string().contains("placement_changed:inode")
}

pub(super) fn apply_limits_pinned(
    dir: &cgroup::Dir,
    abs: &Path,
    limits: &DomainLimits,
) -> Result<EffectiveLimits, PlatformError> {
    dir.verify_unchanged(abs)?;
    cgroup::apply_limits(&dir.path(), &limits_to_core(limits))?;
    Ok(EffectiveLimits {
        requested: limits.clone(),
        effective: read_core_limits(&dir.path())?,
        bound_by: None,
    })
}

pub(super) fn reclaim_pinned(dir: &cgroup::Dir, abs: &Path, bytes: u64) -> Result<Metric<u64>, PlatformError> {
    dir.verify_unchanged(abs)?;
    // §2.11: unsupported/unpermitted reclaim is an explicit Unavailable
    // metric, distinct from a successful Value(0). An inode change above
    // is an Err instead: refusing to act on a replaced domain is not the
    // same signal as a kernel without reclaim support.
    Ok(match cgroup::reclaim(&dir.path(), bytes) {
        Ok(freed) => Metric::Value(freed),
        Err(_) => Metric::Unavailable,
    })
}

pub(super) fn freeze_pinned(dir: &cgroup::Dir, abs: &Path, frozen: bool) -> Result<(), PlatformError> {
    dir.verify_unchanged(abs)?;
    cgroup::freeze(&dir.path(), frozen)
}

pub(super) fn kill_tree_pinned(dir: &cgroup::Dir, abs: &Path) -> Result<KillOutcome, PlatformError> {
    dir.verify_unchanged(abs)?;
    cgroup::write(&dir.path().join("cgroup.kill"), "1", false)?;
    let descendants_left = cgroup::members(&dir.path()).map_or(0, |members| members.len());
    Ok(KillOutcome { descendants_left })
}

pub(super) fn remove_domain_pinned(
    dir: &cgroup::Dir,
    abs: &Path,
    boundary: &Path,
) -> Result<(), PlatformError> {
    dir.verify_unchanged(abs)?;
    if !abs.starts_with(boundary) {
        return Err(unavailable(format!(
            "remove_domain refused: {} is outside control boundary {}",
            abs.display(),
            boundary.display()
        )));
    }
    if cgroup::populated(&dir.path()).unwrap_or(false) {
        return Err(other("domain is populated"));
    }
    // Remove through the pinned parent so a parent replacement cannot
    // redirect the rmdir either; re-check the child inode through the
    // pinned parent immediately before removing.
    let (parent, name) = (
        abs.parent().ok_or_else(|| other("invalid domain id"))?,
        abs.file_name().ok_or_else(|| other("invalid domain id"))?,
    );
    let parent = cgroup::Dir::open_pinned(parent)?;
    let child = parent.path().join(name);
    if cgroup::inode(&child)? != dir.inode() {
        return Err(other(format!(
            "placement_changed:inode: cgroup at {} was replaced",
            abs.display()
        )));
    }
    fs::remove_dir(&child).map_err(|e| io_error(&child, e))
}

/// The Linux backend's control boundary: the configured slice cgroup
/// under the user manager group (D93 slice + manager group). Trait
/// write/kill ops may only act at or below this path.
pub(super) fn control_boundary_abs(backend: &LinuxBackend) -> Option<PathBuf> {
    backend
        .manager_group_path()
        .map(|group| group.join(backend.slice_name()))
}

pub(super) fn ensure_within_boundary(backend: &LinuxBackend, abs: &Path) -> Result<(), PlatformError> {
    let boundary = control_boundary_abs(backend).ok_or_else(|| {
        unavailable("no control boundary (systemd user manager unavailable)")
    })?;
    if abs.starts_with(&boundary) {
        Ok(())
    } else {
        Err(unavailable(format!(
            "domain {} is outside control boundary {}",
            abs.display(),
            boundary.display()
        )))
    }
}

/// Roll back a partially created domain directory after a create
/// failure. A successful rollback returns the original error; a
/// failed rollback is reported combined with it instead of being
/// swallowed (an orphaned domain must be visible, never silent).
pub(super) fn rollback_created_dir(path: &Path, err: PlatformError) -> PlatformError {
    match fs::remove_dir(path) {
        Ok(()) => err,
        Err(rollback) => other(format!(
            "{err}; rollback of {} failed: {rollback}",
            path.display()
        )),
    }
}

pub(super) fn create_domain_at(
    parent_abs: &Path,
    name: &str,
    limits: &DomainLimits,
) -> Result<PathBuf, PlatformError> {
    let mut components = Path::new(name).components();
    if !matches!(components.next(), Some(std::path::Component::Normal(_)))
        || components.next().is_some()
    {
        return Err(other("invalid domain name"));
    }
    let parent = pinned_domain(parent_abs)?;
    let pinned_child = parent.path().join(name);
    fs::create_dir(&pinned_child).map_err(|e| io_error(&pinned_child, e))?;
    let child = match pinned_domain(&pinned_child) {
        Ok(child) => child,
        Err(err) => return Err(rollback_created_dir(&pinned_child, err)),
    };
    if let Err(err) = cgroup::apply_limits(&child.path(), &limits_to_core(limits)) {
        return Err(rollback_created_dir(&pinned_child, err));
    }
    Ok(parent_abs.join(name))
}

pub(super) fn metric_read<T>(value: Option<T>) -> Metric<T> {
    procfs::metric(value)
}

pub(super) fn pressure_sample_at(abs: &Path, domain: &DomainId) -> DomainPressureSample {
    let read = |name: &str| fs::read_to_string(abs.join(name)).ok();
    let number = |name: &str| read(name).and_then(|t| t.trim().parse().ok());
    let events = read("memory.events").unwrap_or_default();
    let event = |key: &str| procfs::metric(procfs::keyed_u64(&events, key));
    // Either limit file unreadable (or unparseable) makes the effective
    // limit Unavailable: the readable one alone must never masquerade as
    // the binding limit. Both present and "max" keeps the documented
    // Value(u64::MAX) unlimited sentinel.
    enum LimitRead {
        Unlimited,
        Finite(u64),
        Unavailable,
    }
    let limit_read = |text: &str| match text.trim() {
        "max" => LimitRead::Unlimited,
        value => match value.parse() {
            Ok(bytes) => LimitRead::Finite(bytes),
            Err(_) => LimitRead::Unavailable,
        },
    };
    let effective_limit = match (read("memory.max"), read("memory.high")) {
        (Some(max), Some(high)) => {
            match (limit_read(&max), limit_read(&high)) {
                (LimitRead::Unavailable, _) | (_, LimitRead::Unavailable) => {
                    Metric::Unavailable
                }
                (LimitRead::Unlimited, LimitRead::Unlimited) => Metric::Value(u64::MAX),
                (LimitRead::Finite(a), LimitRead::Unlimited) => Metric::Value(a),
                (LimitRead::Unlimited, LimitRead::Finite(b)) => Metric::Value(b),
                (LimitRead::Finite(a), LimitRead::Finite(b)) => Metric::Value(a.min(b)),
            }
        }
        _ => Metric::Unavailable,
    };
    DomainPressureSample {
        domain: domain.clone(),
        memory_current_bytes: metric_read(number("memory.current")),
        effective_limit_bytes: effective_limit,
        events_high: event("high"),
        events_max: event("max"),
        events_oom: event("oom"),
        events_oom_kill: event("oom_kill"),
        psi_memory: metric_read(
            read("memory.pressure")
                .and_then(|text| procfs::parse_psi(&text))
                .filter(|psi| psi.full.is_some()),
        ),
    }
}


impl ResourceDomainBackend for LinuxBackend {
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            core: self.core_capabilities(),
            platform: self.platform_capabilities(),
        }
    }

    fn create_domain(&self, req: &CreateDomainRequest) -> Result<DomainId, PlatformError> {
        let parent = match &req.parent {
            Some(parent) => domain_abs(parent)?,
            None => PathBuf::from(cgroup::MOUNT),
        };
        ensure_within_boundary(self, &parent)?;
        let path = create_domain_at(&parent, &req.name, &req.limits)?;
        Ok(DomainId(cgroup::relative(&path)?))
    }

    fn apply_limits(
        &self,
        domain: &DomainId,
        limits: &DomainLimits,
    ) -> Result<EffectiveLimits, PlatformError> {
        let abs = domain_abs(domain)?;
        ensure_within_boundary(self, &abs)?;
        let dir = pinned_domain(&abs)?;
        apply_limits_pinned(&dir, &abs, limits)
    }

    fn usage(&self, domain: &DomainId) -> Result<DomainUsage, PlatformError> {
        let abs = domain_abs(domain)?;
        let usage = cgroup::usage(&abs)?;
        let events = (|| {
            let text = fs::read_to_string(abs.join("memory.events")).ok()?;
            let max_text = fs::read_to_string(abs.join("memory.max")).ok()?;
            Some(MemoryEvents {
                max: procfs::keyed_u64(&text, "max")?,
                oom: procfs::keyed_u64(&text, "oom")?,
                oom_kill: procfs::keyed_u64(&text, "oom_kill")?,
                oom_group_kill: procfs::keyed_u64(&text, "oom_group_kill").unwrap_or(0),
                memory_max: finite(&max_text),
            })
        })();
        Ok(DomainUsage {
            memory_current_bytes: Metric::Value(usage.memory_current),
            cpu_usec: usage.cpu_usage_usec,
            pids_current: usage.pids,
            populated: metric_read(cgroup::populated(&abs).ok()),
            memory_events: events,
        })
    }

    fn admission_snapshot(
        &self,
        domains: &[DomainId],
    ) -> Result<Vec<AdmissionDomainSnapshot>, PlatformError> {
        // Honour the requested scope (trait contract): a non-empty list
        // returns only those domains (the synthetic host snapshot only
        // when "/" was requested); empty keeps the legacy full walk.
        let scoped = |domain: &DomainId| {
            domains.is_empty() || domains.iter().any(|d| d == domain)
        };
        let mut snapshots: Vec<AdmissionDomainSnapshot> = cgroup::admission_memory_limits(
            self.manager_group_path().as_deref(),
            self.slice_name(),
        )?
        .iter()
        .map(|limit| {
            AdmissionDomainSnapshot::from(
                &vivarium_core::admission::AdmissionDomainSnapshot::from_cgroup_limit(limit),
            )
        })
        .filter(|snapshot| scoped(&snapshot.domain))
        .collect();
        if scoped(&DomainId("/".to_owned())) {
            let host = procfs::host_memory()?;
            snapshots.push(AdmissionDomainSnapshot {
                domain: DomainId("/".to_owned()),
                control: MemoryControl::Max,
                limit_bytes: None,
                current_bytes: Metric::Value(host.total.saturating_sub(host.available)),
                a_bytes: Metric::Value(i128::from(host.available)),
            });
        }
        Ok(snapshots)
    }

    fn host_memory(&self) -> Result<HostMemory, PlatformError> {
        procfs::host_memory()
    }

    fn pressure(&self, kind: PressureKind) -> Result<Metric<Psi>, PlatformError> {
        let resource = match kind {
            PressureKind::Memory => PsiResource::Memory,
            PressureKind::Cpu => PsiResource::Cpu,
            PressureKind::Io => PsiResource::Io,
        };
        Ok(procfs::host_psi(resource))
    }

    fn pressure_sample(&self, domain: &DomainId) -> Result<DomainPressureSample, PlatformError> {
        Ok(pressure_sample_at(&domain_abs(domain)?, domain))
    }

    fn reclaim(&self, domain: &DomainId, bytes: u64) -> Result<Metric<u64>, PlatformError> {
        let abs = domain_abs(domain)?;
        ensure_within_boundary(self, &abs)?;
        let dir = match pinned_domain(&abs) {
            Ok(dir) => dir,
            Err(err) if is_placement_changed(&err) => return Err(err),
            Err(_) => return Ok(Metric::Unavailable),
        };
        reclaim_pinned(&dir, &abs, bytes)
    }

    fn freeze(&self, domain: &DomainId, frozen: bool) -> Result<(), PlatformError> {
        let abs = domain_abs(domain)?;
        ensure_within_boundary(self, &abs)?;
        let dir = pinned_domain(&abs)?;
        freeze_pinned(&dir, &abs, frozen)
    }

    fn kill_tree(&self, domain: &DomainId) -> Result<KillOutcome, PlatformError> {
        let abs = domain_abs(domain)?;
        ensure_within_boundary(self, &abs)?;
        let dir = pinned_domain(&abs)?;
        kill_tree_pinned(&dir, &abs)
    }

    fn is_populated(&self, domain: &DomainId) -> Result<Metric<bool>, PlatformError> {
        Ok(metric_read(cgroup::populated(&domain_abs(domain)?).ok()))
    }

    fn remove_domain(&self, domain: &DomainId) -> Result<(), PlatformError> {
        let abs = domain_abs(domain)?;
        let boundary = control_boundary_abs(self).ok_or_else(|| {
            unavailable("no control boundary (systemd user manager unavailable)")
        })?;
        let dir = pinned_domain(&abs)?;
        remove_domain_pinned(&dir, &abs, &boundary)
    }

    fn manager_domain(&self) -> Result<Option<DomainId>, PlatformError> {
        Ok(self
            .manager_group_path()
            .and_then(|path| cgroup::relative(&path).ok())
            .map(DomainId))
    }
}

