//! Host-fact readers for the placement probe: systemd unit queries,
//! cgroupfs/procfs reads, and `read_facts` assembly.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use vivarium_core::runtime_model::{LimitReading, PlacementDiagnostic};

use crate::{procfs, run_bounded};

use super::{AncestorFacts, ProbeFacts};

/// Bounded deadline for one read-only `systemctl --user` query (SP-5 used
/// 5 s; the v0.1 doctor probe uses a longer one, but placement must not
/// stall a launch on a hung user manager).
pub const SYSTEMCTL_TIMEOUT: Duration = Duration::from_secs(5);


/// systemd unit delegation facts for one unit (`Delegate`,
/// `DelegateControllers`, `OOMPolicy`).
#[derive(Debug, Clone, PartialEq, Default)]

pub struct UnitQuery {
    pub delegate_yes: bool,
    pub delegate_controllers: Vec<String>,
    pub oom_policy: String,
}

/// Where systemd answers come from: the real user manager, or a fake
/// map for temp-tree tests (unknown units answer "not delegated").
#[derive(Debug, Clone)]
pub enum SystemdSource {
    Real,
    Fake {
        running: bool,
        units: BTreeMap<String, UnitQuery>,
    },
}

/// The filesystem roots the probe reads. Real: `/sys/fs/cgroup`, `/proc`,
/// `/mnt`. Tests point every root at a temp dir.
#[derive(Debug, Clone)]
pub struct ProbeSource {
    pub cgroup_root: PathBuf,
    pub proc_root: PathBuf,
    pub euid: u32,
    /// PID of the probing process itself (excluded from the sole-process
    /// check when it differs from the target, mirroring SP-5).
    pub probe_pid: u32,
    pub mnt_prefix: PathBuf,
    pub systemd: SystemdSource,
}

impl ProbeSource {
    pub fn real() -> Self {
        Self {
            cgroup_root: PathBuf::from(crate::cgroup::MOUNT),
            proc_root: PathBuf::from("/proc"),
            euid: crate::uid(),
            probe_pid: std::process::id(),
            mnt_prefix: PathBuf::from("/mnt"),
            systemd: SystemdSource::Real,
        }
    }

    fn systemd_user_available(&self) -> bool {
        match &self.systemd {
            SystemdSource::Fake { running, .. } => *running,
            SystemdSource::Real => run_bounded(
                Command::new("systemctl").args(["--user", "is-system-running"]),
                SYSTEMCTL_TIMEOUT,
            )
            .is_ok_and(|result| {
                result.status.success()
                    && matches!(
                        String::from_utf8_lossy(&result.stdout).trim(),
                        "running" | "degraded"
                    )
            }),
        }
    }

    fn unit_query(&self, unit: &str) -> UnitQuery {
        match &self.systemd {
            SystemdSource::Fake { units, .. } => units.get(unit).cloned().unwrap_or_default(),
            SystemdSource::Real => {
                let result = run_bounded(
                    Command::new("systemctl").args([
                        "--user",
                        "show",
                        "-p",
                        "Delegate",
                        "-p",
                        "DelegateControllers",
                        "-p",
                        "OOMPolicy",
                        unit,
                    ]),
                    SYSTEMCTL_TIMEOUT,
                );
                let Ok(result) = result else {
                    return UnitQuery::default();
                };
                if !result.status.success() {
                    return UnitQuery::default();
                }
                let mut query = UnitQuery::default();
                for line in String::from_utf8_lossy(&result.stdout).lines() {
                    let Some((key, value)) = line.split_once('=') else {
                        continue;
                    };
                    match key {
                        "Delegate" => query.delegate_yes = value.trim() == "yes",
                        "DelegateControllers" => {
                            query.delegate_controllers =
                                value.split_whitespace().map(str::to_owned).collect()
                        }
                        "OOMPolicy" => query.oom_policy = value.trim().to_owned(),
                        _ => {}
                    }
                }
                query
            }
        }
    }
}

fn unit_name(name: &str) -> Option<String> {
    let (stem, suffix) = name.rsplit_once('.')?;
    if stem.is_empty() || !matches!(suffix, "slice" | "scope" | "service") {
        return None;
    }
    name.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '@' | ':'))
        .then(|| name.to_owned())
}

fn read_limit(abs: &Path, name: &str) -> LimitReading {
    match fs::read_to_string(abs.join(name)) {
        Ok(text) => match text.trim() {
            "max" => LimitReading::Unlimited,
            value => match value.parse::<u64>() {
                Ok(bytes) => LimitReading::Finite(bytes),
                Err(_) => LimitReading::Unavailable {
                    reason: format!("invalid {name} reading: {value:?}"),
                },
            },
        },
        Err(err) => LimitReading::Unavailable {
            reason: format!("{name} unreadable: {err}"),
        },
    }
}

fn read_text(abs: &Path, name: &str) -> String {
    fs::read_to_string(abs.join(name))
        .map(|text| text.trim().to_owned())
        .unwrap_or_default()
}

/// True when mountinfo text mounts a unified cgroup2 hierarchy.
pub fn mountinfo_has_cgroup2(text: &str) -> bool {
    text.lines().any(|line| {
        line.rsplit(" - ")
            .next()
            .and_then(|tail| tail.split_whitespace().next())
            == Some("cgroup2")
    })
}

fn subtree_procs(abs: &Path) -> BTreeSet<u32> {
    fn walk(dir: &Path, found: &mut BTreeSet<u32>) {
        if let Ok(procs) = fs::read_to_string(dir.join("cgroup.procs")) {
            found.extend(
                procs
                    .split_whitespace()
                    .filter_map(|tok| tok.parse::<u32>().ok()),
            );
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                walk(&entry.path(), found);
            }
        }
    }
    let mut found = BTreeSet::new();
    walk(abs, &mut found);
    found
}

fn writable_by(path: &Path, euid: u32) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if metadata.uid() != euid {
        return false;
    }
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()) else {
        return false;
    };
    // SAFETY: c_path is a valid NUL-terminated C string for this call.
    unsafe { libc::access(c_path.as_ptr(), libc::W_OK) == 0 }
}

fn is_windows_binary(source: &ProbeSource, pid: u32) -> bool {
    let exe = source.proc_root.join(pid.to_string()).join("exe");
    let Ok(target) = fs::read_link(&exe) else {
        return false;
    };
    let target = target.to_string_lossy();
    let target = target.strip_suffix(" (deleted)").unwrap_or(&target);
    let prefix = format!(
        "{}/",
        source.mnt_prefix.to_string_lossy().trim_end_matches('/')
    );
    if !target.starts_with(&prefix) {
        return false;
    }
    use std::io::Read;
    let mut head = [0u8; 2];
    fs::File::open(target)
        .and_then(|mut file| file.read_exact(&mut head))
        .is_ok()
        && head == *b"MZ"
}

fn path_is_ancestor_or_same(ancestor: &Path, path: &Path) -> bool {
    path == ancestor
        || path
            .to_str()
            .and_then(|p| ancestor.to_str().map(|a| (p, a.trim_end_matches('/'))))
            .is_some_and(|(p, a)| p.starts_with(a) && p.as_bytes().get(a.len()) == Some(&b'/'))
}

/// Read [`ProbeFacts`] for `pid` from `source`. `delegated_roots` are
/// roots whose subtree counts as delegated next to systemd
/// `Delegate=yes` (D63): the nearest unit ancestor (the host) must be
/// at or below a root. Config entries are absolute cgroup paths
/// (relative to the cgroup root, as in `/proc/<pid>/cgroup`); a
/// filesystem-absolute path already under the cgroup root (the SP-5
/// prototype form) is also accepted. Fails with `cgroup_v1` when the
/// target's cgroup cannot be read.
pub fn read_facts(
    source: &ProbeSource,
    pid: u32,
    delegated_roots: &[PathBuf],
    allow_parent_limit_escape: bool,
) -> Result<ProbeFacts, PlacementDiagnostic> {
    let cgroup_text = fs::read_to_string(source.proc_root.join(pid.to_string()).join("cgroup"))
        .map_err(|_| PlacementDiagnostic::CgroupV1)?;
    let caller_rel = procfs::parse_cgroup(&cgroup_text)
        .map(str::to_owned)
        .ok_or(PlacementDiagnostic::CgroupV1)?;

    let mountinfo = fs::read_to_string(source.proc_root.join(pid.to_string()).join("mountinfo"))
        .ok()
        .or_else(|| {
            fs::read_to_string(
                source
                    .proc_root
                    .join(source.probe_pid.to_string())
                    .join("mountinfo"),
            )
            .ok()
        })
        .unwrap_or_default();
    let cgroup_v2 = mountinfo_has_cgroup2(&mountinfo);

    // Ancestor walk, caller first, root last.
    let mut ancestors = Vec::new();
    let mut current = caller_rel.clone();
    loop {
        let abs = if current == "/" {
            source.cgroup_root.clone()
        } else {
            source.cgroup_root.join(current.trim_start_matches('/'))
        };
        let name = current.rsplit('/').next().unwrap_or("");
        let cgroup_type = if current == "/" {
            (String::new(), true)
        } else {
            match fs::read_to_string(abs.join("cgroup.type")) {
                Ok(text) => (text.trim().to_owned(), true),
                Err(_) => (String::new(), false),
            }
        };
        let (inode, owner_uid) = fs::metadata(&abs)
            .map(|m| (m.ino(), m.uid()))
            .unwrap_or((0, 0));
        ancestors.push(AncestorFacts {
            unit: unit_name(name),
            path_rel: current.clone(),
            inode,
            owner_uid,
            cgroup_type: cgroup_type.0,
            cgroup_type_readable: cgroup_type.1,
            controllers: read_text(&abs, "cgroup.controllers")
                .split_whitespace()
                .map(str::to_owned)
                .collect(),
            memory_max: read_limit(&abs, "memory.max"),
            memory_high: read_limit(&abs, "memory.high"),
        });
        if current == "/" {
            break;
        }
        current = match current.rsplit_once('/') {
            Some(("", _)) | None => "/".to_owned(),
            Some((head, _)) => head.to_owned(),
        };
    }

    let host_index = ancestors.iter().position(|a| a.unit.is_some());
    let (delegated, delegate_controllers, host_oom_policy, sole_process, foreign_owner) =
        match host_index {
            Some(index) => {
                let host = &ancestors[index];
                let host_abs = if host.path_rel == "/" {
                    source.cgroup_root.clone()
                } else {
                    source
                        .cgroup_root
                        .join(host.path_rel.trim_start_matches('/'))
                };
                let query = host
                    .unit
                    .as_ref()
                    .map(|unit| source.unit_query(unit))
                    .unwrap_or_default();
                let root_delegated = delegated_roots.iter().any(|root| {
                    // Absolute cgroup path: resolve under the cgroup
                    // root. Relative paths are already root-relative.
                    let root_abs = source
                        .cgroup_root
                        .join(root.strip_prefix("/").unwrap_or(root));
                    path_is_ancestor_or_same(&root_abs, &host_abs)
                        // SP-5 prototype form: a filesystem-absolute
                        // path strictly under the cgroup root. A path
                        // at or above the cgroup root (e.g. `/sys`)
                        // must not delegate the whole hierarchy.
                        || (root != &source.cgroup_root
                            && path_is_ancestor_or_same(&source.cgroup_root, root)
                            && path_is_ancestor_or_same(root, &host_abs))
                });
                let mut procs = subtree_procs(&host_abs);
                if source.probe_pid != pid {
                    procs.remove(&source.probe_pid);
                }
                let sole = procs.len() == 1 && procs.contains(&pid);
                let foreign = host.owner_uid != source.euid
                    || !["cgroup.procs", "cgroup.subtree_control", "cgroup.kill"]
                        .iter()
                        .all(|name| writable_by(&host_abs.join(name), source.euid));
                (
                    root_delegated || query.delegate_yes,
                    query.delegate_controllers,
                    query.oom_policy,
                    sole,
                    foreign,
                )
            }
            None => (false, Vec::new(), String::new(), false, false),
        };

    Ok(ProbeFacts {
        systemd_user_available: source.systemd_user_available(),
        windows_binary: is_windows_binary(source, pid),
        caller_rel,
        ancestors,
        cgroup_v2,
        delegated,
        delegate_controllers,
        host_oom_policy,
        sole_process,
        foreign_owner,
        allow_parent_limit_escape,
    })
}
