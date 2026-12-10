//! Linux placement probe and selection (ARCHITECTURE §2.1/§2.6/§2.12,
//! D44/D61/D63/D69/D80): a Rust port of the SP-5 prototype probe
//! (`.vivarium/evidence/v0.2-sp5/probe.py`, cases a–f + shell).
//!
//! The probe is read-only: it reads the caller's cgroup files, walks the
//! ancestors to the root, and runs bounded read-only
//! `systemctl --user show` queries. It never writes a cgroup file.
//! `prepare()` for Nested is intentionally not implemented here (no
//! writes to a real cgroup in product code yet); the Linux backend's
//! `prepare` refuses Nested plans.
//!
//! Layering for testability:
//! - [`ProbeFacts`] + [`evaluate_probe`] + [`select_placement`] are pure
//!   functions over plain data (the §2.6 codes, the §2.12 fingerprint,
//!   and the §2.1 selection steps 1–6).
//! - [`probe_with_source`] reads facts from a [`ProbeSource`] (real
//!   `/sys/fs/cgroup` + `/proc` + systemctl, or a fake tree in a temp
//!   dir) and builds a [`PlacementPlan`].
//!
//! Both policy inputs are trusted-global-config keys in
//! `vivarium-core` (`placement.allow_parent_limit_escape` and
//! `placement.delegated_roots`, D61/D63): the Linux entry point
//! forwards them from the `PlacementContext`, and a repository config
//! cannot set either. `allow_parent_limit_escape = true` permits
//! Standalone under a finite ancestor; the selection marks this
//! (`Selection::parent_limit_escape_allowed`) so the caller records
//! an event (ARCHITECTURE §2.1 step 4). A delegated root recognizes the
//! nearest unit ancestor (the Nested host) at or below that cgroup
//! path, next to systemd `Delegate=yes`; every other §2.6 check
//! (sole process, threaded/unreadable type, controllers, owner)
//! still applies.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use vivarium_core::runtime_model::{
    AncestorLimit, DelegateState, FingerprintNode, LimitReading, PlacementDiagnostic,
    PlacementFingerprint,
};

use super::{Diagnostic, DomainId, PlacementKind, PlacementPlan};
use crate::{procfs, run_bounded};

/// Bounded deadline for one read-only `systemctl --user` query (SP-5 used
/// 5 s; the v0.1 doctor probe uses a longer one, but placement must not
/// stall a launch on a hung user manager).
pub const SYSTEMCTL_TIMEOUT: Duration = Duration::from_secs(5);

fn diag(code: &str) -> Diagnostic {
    Diagnostic {
        code: code.to_owned(),
    }
}

fn diags(codes: &[PlacementDiagnostic]) -> Vec<Diagnostic> {
    codes.iter().map(|d| diag(&d.code())).collect()
}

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

/// One ancestor cgroup's probe facts (caller first, root last).
#[derive(Debug, Clone, PartialEq)]
pub struct AncestorFacts {
    /// Path relative to the cgroup root, `/`-prefixed (`/` for the root).
    pub path_rel: String,
    pub unit: Option<String>,
    pub inode: u64,
    pub owner_uid: u32,
    pub cgroup_type: String,
    /// False when a non-root node's `cgroup.type` could not be read (the
    /// root has no such file, so it is always readable-as-empty). An
    /// unreadable type is never taken as "not threaded".
    pub cgroup_type_readable: bool,
    pub controllers: Vec<String>,
    pub memory_max: LimitReading,
    pub memory_high: LimitReading,
}

impl AncestorFacts {
    /// Effective finite limit: the smaller finite of `memory.max` /
    /// `memory.high`, with its control file name (SP-5 `finite` list).
    /// True when a non-root node's `memory.max` or `memory.high` could
    /// not be read: its limit is unknown, never taken as "no limit".
    fn limit_unknown(&self) -> bool {
        self.path_rel != "/"
            && (matches!(self.memory_max, LimitReading::Unavailable { .. })
                || matches!(self.memory_high, LimitReading::Unavailable { .. }))
    }

    fn finite_limit(&self) -> Option<(&'static str, u64)> {
        let candidates = [
            ("memory.max", self.memory_max.finite()),
            ("memory.high", self.memory_high.finite()),
        ];
        candidates
            .into_iter()
            .filter_map(|(name, value)| value.map(|bytes| (name, bytes)))
            .min_by_key(|(_, bytes)| *bytes)
    }
}

/// Everything §2.6 evaluation needs, as plain data.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeFacts {
    pub caller_rel: String,
    /// Caller (index 0) up to the cgroup root.
    pub ancestors: Vec<AncestorFacts>,
    pub cgroup_v2: bool,
    pub systemd_user_available: bool,
    pub delegated: bool,
    pub delegate_controllers: Vec<String>,
    pub host_oom_policy: String,
    pub sole_process: bool,
    pub foreign_owner: bool,
    pub windows_binary: bool,
    /// `placement.allow_parent_limit_escape` (D61) from the trusted
    /// global config, forwarded by the Linux entry point.
    pub allow_parent_limit_escape: bool,
}

impl ProbeFacts {
    /// Nearest systemd-unit ancestor (the proposed Nested host), if any.
    pub fn host(&self) -> Option<&AncestorFacts> {
        self.ancestors.iter().find(|a| a.unit.is_some())
    }

    pub fn host_is_scope(&self) -> bool {
        self.host()
            .is_some_and(|h| h.unit.as_deref().is_some_and(|u| u.ends_with(".scope")))
    }

    fn finite_ancestors(&self) -> Vec<&AncestorFacts> {
        self.ancestors
            .iter()
            .filter(|a| a.finite_limit().is_some())
            .collect()
    }
}

/// Pure §2.6 evaluation: per-strategy diagnostic codes, the §2.12
/// fingerprint, and the admission-domain list.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeEvaluation {
    pub nested_codes: Vec<PlacementDiagnostic>,
    pub standalone_codes: Vec<PlacementDiagnostic>,
    pub fingerprint: PlacementFingerprint,
    pub host_rel: Option<String>,
    pub host_is_scope: bool,
    /// Finite-limit ancestors (innermost first) plus the host domain `/`.
    pub admission_domains: Vec<DomainId>,
}

pub fn evaluate_probe(facts: &ProbeFacts) -> ProbeEvaluation {
    let host = facts.host();
    let caller_type_threaded = facts
        .ancestors
        .first()
        .is_some_and(|a| a.cgroup_type.split_whitespace().any(|t| t == "threaded"));
    let host_type_threaded = host.is_some_and(|h| {
        let mut tokens = h.cgroup_type.split_whitespace();
        tokens.next() == Some("threaded") && tokens.next().is_none()
    });

    // Nested codes, in SP-5's append order.
    let mut nested_codes = Vec::new();
    if !facts.cgroup_v2 {
        nested_codes.push(PlacementDiagnostic::CgroupV1);
    }
    if host_type_threaded || caller_type_threaded {
        nested_codes.push(PlacementDiagnostic::ThreadedCgroup);
    }
    // Fail closed (§2.11): an unreadable caller/host `cgroup.type` or an
    // unreadable ancestor limit leaves Nested unverified.
    let type_unknown = facts
        .ancestors
        .first()
        .is_some_and(|a| !a.cgroup_type_readable)
        || host.is_some_and(|h| !h.cgroup_type_readable);
    let limits_unknown = facts.ancestors.iter().any(AncestorFacts::limit_unknown);
    if type_unknown || limits_unknown {
        nested_codes.push(PlacementDiagnostic::DomainMetricsUnavailable);
    }
    if !facts.delegated {
        nested_codes.push(PlacementDiagnostic::NotDelegated);
    }
    if facts.foreign_owner {
        nested_codes.push(PlacementDiagnostic::ForeignOwner);
    }
    if host.is_some() && !facts.sole_process {
        nested_codes.push(PlacementDiagnostic::NotSoleProcess);
    }
    let host_controllers: &[String] = host.map_or(&[], |h| h.controllers.as_slice());
    for controller in ["memory", "cpu"] {
        if !host_controllers.iter().any(|c| c == controller) {
            nested_codes.push(PlacementDiagnostic::ControllerMissing(
                controller.to_owned(),
            ));
        }
    }
    if facts.windows_binary {
        nested_codes.push(PlacementDiagnostic::WindowsBinary);
    }

    // Standalone codes, in SP-5's append order.
    let mut standalone_codes = Vec::new();
    if !facts.cgroup_v2 {
        standalone_codes.push(PlacementDiagnostic::CgroupV1);
    }
    if !facts.finite_ancestors().is_empty() && !facts.allow_parent_limit_escape {
        standalone_codes.push(PlacementDiagnostic::ParentLimitEscape);
    }
    // Fail closed: an unreadable ancestor limit could hide a finite limit
    // that Standalone would escape (D61), so the escape check is unverified.
    if limits_unknown {
        standalone_codes.push(PlacementDiagnostic::DomainMetricsUnavailable);
    }
    if !facts.systemd_user_available {
        standalone_codes.push(PlacementDiagnostic::NoSystemdUser);
    }
    if facts.windows_binary {
        standalone_codes.push(PlacementDiagnostic::WindowsBinary);
    }

    let fingerprint = PlacementFingerprint {
        nodes: facts
            .ancestors
            .iter()
            .map(|a| FingerprintNode {
                path: a.path_rel.trim_start_matches('/').to_owned(),
                inode: a.inode,
                owner_uid: a.owner_uid,
                cgroup_type: a.cgroup_type.clone(),
            })
            .collect(),
        ancestor_limits: facts
            .finite_ancestors()
            .into_iter()
            .map(|a| AncestorLimit {
                path: a.path_rel.trim_start_matches('/').to_owned(),
                memory_max: a.memory_max.clone(),
                memory_high: a.memory_high.clone(),
            })
            .collect(),
        delegate: DelegateState {
            delegated: facts.delegated,
            controllers: facts.delegate_controllers.clone(),
        },
        oom_policy: facts.host_oom_policy.clone(),
        host_controllers: host_controllers.to_vec(),
        sole_process: facts.sole_process,
    };

    let mut admission_domains: Vec<DomainId> = facts
        .finite_ancestors()
        .into_iter()
        .map(|a| DomainId(a.path_rel.clone()))
        .collect();
    admission_domains.push(DomainId("/".to_owned()));

    ProbeEvaluation {
        nested_codes,
        standalone_codes,
        fingerprint,
        host_rel: host.map(|h| h.path_rel.clone()),
        host_is_scope: facts.host_is_scope(),
        admission_domains,
    }
}

/// Result of the pure §2.1 selection steps 1–6.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub kind: PlacementKind,
    /// Step 2: a PID-tracking harness forces InPlaceExec (the placement
    /// choice itself is unaffected; the launch kind is recorded here for
    /// the later exec wiring).
    pub forced_in_place_exec: bool,
    /// Step 4 / D61: Standalone under a finite ancestor, permitted only
    /// by `placement.allow_parent_limit_escape`. The caller records an
    /// event for this; the probe is read-only.
    pub parent_limit_escape_allowed: bool,
}

/// Pure §2.1 selection (steps 1–6), including SP-5's scope rule: a caller
/// directly in a harness `.scope` that is not Nested-eligible is refused
/// with the Nested codes instead of being extracted into a Standalone
/// scope (D44). `tracks_pid` comes from the harness capabilities
/// (§2.1 step 2 / §2.9).
pub fn select_placement(
    requested: Option<PlacementKind>,
    tracks_pid: bool,
    facts: &ProbeFacts,
    evaluation: &ProbeEvaluation,
) -> Result<Selection, Vec<PlacementDiagnostic>> {
    let forced_in_place_exec = tracks_pid;
    // Step 4 event marker: only a Standalone selection under a finite
    // ancestor with the policy flag set counts as an escape.
    let parent_limit_escape_allowed =
        facts.allow_parent_limit_escape && !facts.finite_ancestors().is_empty();
    // Step 1: a fixed placement runs only that strategy's probe.
    match requested {
        Some(PlacementKind::Adopt) => {
            // Step 6: registering an already-running process is Adopt.
            return Ok(Selection {
                kind: PlacementKind::Adopt,
                forced_in_place_exec: false,
                parent_limit_escape_allowed: false,
            });
        }
        Some(PlacementKind::Nested) => {
            return if evaluation.nested_codes.is_empty() {
                Ok(Selection {
                    kind: PlacementKind::Nested,
                    forced_in_place_exec,
                    parent_limit_escape_allowed: false,
                })
            } else {
                Err(evaluation.nested_codes.clone())
            };
        }
        Some(PlacementKind::Standalone) => {
            return if evaluation.standalone_codes.is_empty() {
                Ok(Selection {
                    kind: PlacementKind::Standalone,
                    forced_in_place_exec,
                    parent_limit_escape_allowed,
                })
            } else {
                Err(evaluation.standalone_codes.clone())
            };
        }
        None => {}
    }

    // Auto mode (SP-5 order): threaded refuses outright, then Nested,
    // then the scope rule, then Standalone, then refuse Standalone codes.
    if evaluation
        .nested_codes
        .contains(&PlacementDiagnostic::ThreadedCgroup)
    {
        return Err(evaluation.nested_codes.clone());
    }
    // Step 3: delegated sole-process caller cgroup -> Nested.
    if evaluation.nested_codes.is_empty() {
        return Ok(Selection {
            kind: PlacementKind::Nested,
            forced_in_place_exec,
            parent_limit_escape_allowed: false,
        });
    }
    if evaluation.host_is_scope {
        return Err(evaluation.nested_codes.clone());
    }
    // Steps 4–5: refuse `parent_limit_escape` (inside the Standalone
    // codes) unless the policy flag already allowed it in evaluation;
    // otherwise Standalone.
    if evaluation.standalone_codes.is_empty() {
        return Ok(Selection {
            kind: PlacementKind::Standalone,
            forced_in_place_exec,
            parent_limit_escape_allowed,
        });
    }
    Err(evaluation.standalone_codes.clone())
}

fn build_plan(
    selection: Selection,
    facts: &ProbeFacts,
    evaluation: &ProbeEvaluation,
) -> PlacementPlan {
    let host_rel = evaluation.host_rel.clone();
    let under_host = |suffix: &str| -> Option<DomainId> {
        host_rel
            .as_ref()
            .map(|host| DomainId(format!("{}/{}", host.trim_end_matches('/'), suffix)))
    };
    let caller = DomainId(facts.caller_rel.clone());
    let (host_domain, control_boundary, accounting_domain) = match selection.kind {
        PlacementKind::Nested => (
            host_rel.clone().map(DomainId),
            under_host("vivarium"),
            under_host("vivarium/workload"),
        ),
        PlacementKind::Standalone => (None, None, Some(caller)),
        PlacementKind::Adopt => (host_rel.clone().map(DomainId), None, Some(caller)),
    };
    PlacementPlan {
        kind: selection.kind,
        host_domain,
        control_boundary,
        admission_domains: evaluation.admission_domains.clone(),
        accounting_domain,
        host_oom_policy: (!facts.host_oom_policy.is_empty()).then(|| facts.host_oom_policy.clone()),
        fingerprint: Some(evaluation.fingerprint.clone()),
        forced_in_place_exec: selection.forced_in_place_exec,
        accepts_vivarium_kill: false,
        accepts_scope_termination: false,
        probe_pid: 0,
        probe_requested: None,
        probe_tracks_pid: false,
        probe_allow_parent_limit_escape: false,
        probe_delegated_roots: Vec::new(),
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

/// Full probe: read facts from `source`, evaluate §2.6, select §2.1,
/// build the plan (with fingerprint). Side-effect free.
pub fn probe_with_source(
    source: &ProbeSource,
    pid: u32,
    requested: Option<PlacementKind>,
    tracks_pid: bool,
    allow_parent_limit_escape: bool,
    delegated_roots: &[PathBuf],
) -> Result<PlacementPlan, Vec<Diagnostic>> {
    let facts = read_facts(source, pid, delegated_roots, allow_parent_limit_escape)
        .map_err(|d| vec![diag(&d.code())])?;
    let evaluation = evaluate_probe(&facts);
    let selection = select_placement(requested, tracks_pid, &facts, &evaluation)
        .map_err(|codes| diags(&codes))?;
    Ok(build_plan(selection, &facts, &evaluation))
}

/// Re-read the §2.12 fingerprint for `pid` from `source` (same facts
/// pipeline as `probe_with_source`, minus selection): `prepare` diffs
/// this against the plan's stamped fingerprint and refuses on the
/// first changed field instead of trusting a stale plan.
pub(crate) fn fingerprint_now(
    source: &ProbeSource,
    pid: u32,
    delegated_roots: &[PathBuf],
    allow_parent_limit_escape: bool,
) -> Result<vivarium_core::runtime_model::PlacementFingerprint, Vec<Diagnostic>> {
    let facts = read_facts(source, pid, delegated_roots, allow_parent_limit_escape)
        .map_err(|d| vec![diag(&d.code())])?;
    Ok(evaluate_probe(&facts).fingerprint)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PID: u32 = 4242;

    fn ancestor(
        path_rel: &str,
        unit: Option<&str>,
        max: LimitReading,
        high: LimitReading,
    ) -> AncestorFacts {
        AncestorFacts {
            path_rel: path_rel.to_owned(),
            unit: unit.map(str::to_owned),
            inode: 100,
            owner_uid: 1000,
            cgroup_type: "domain".to_owned(),
            cgroup_type_readable: true,
            controllers: vec!["cpu".into(), "memory".into(), "pids".into()],
            memory_max: max,
            memory_high: high,
        }
    }

    fn unlimited() -> LimitReading {
        LimitReading::Unlimited
    }

    /// Base facts: delegated sole scope caller, no finite ancestor.
    fn base_facts() -> ProbeFacts {
        ProbeFacts {
            caller_rel: "/user.slice/user-1000.slice/session.scope".to_owned(),
            ancestors: vec![
                ancestor(
                    "/user.slice/user-1000.slice/session.scope",
                    Some("session.scope"),
                    unlimited(),
                    unlimited(),
                ),
                ancestor(
                    "/user.slice/user-1000.slice",
                    Some("user-1000.slice"),
                    unlimited(),
                    unlimited(),
                ),
                ancestor("/user.slice", Some("user.slice"), unlimited(), unlimited()),
                ancestor("/", None, unlimited(), unlimited()),
            ],
            cgroup_v2: true,
            systemd_user_available: true,
            delegated: true,
            delegate_controllers: vec!["cpu".into(), "memory".into(), "pids".into()],
            host_oom_policy: "continue".to_owned(),
            sole_process: true,
            foreign_owner: false,
            windows_binary: false,
            allow_parent_limit_escape: false,
        }
    }

    fn select(
        facts: &ProbeFacts,
        requested: Option<PlacementKind>,
        tracks_pid: bool,
    ) -> Result<Selection, Vec<PlacementDiagnostic>> {
        let evaluation = evaluate_probe(facts);
        select_placement(requested, tracks_pid, facts, &evaluation)
    }

    fn codes(facts: &ProbeFacts, requested: Option<PlacementKind>) -> Vec<String> {
        select(facts, requested, false)
            .unwrap_err()
            .iter()
            .map(|d| d.code())
            .collect()
    }

    // ---- pure §2.1 selection table -------------------------------------

    #[test]
    fn fixed_nested_eligible_and_refused() {
        let facts = base_facts();
        let sel = select(&facts, Some(PlacementKind::Nested), false).unwrap();
        assert_eq!(sel.kind, PlacementKind::Nested);

        let mut facts = base_facts();
        facts.delegated = false;
        assert_eq!(
            codes(&facts, Some(PlacementKind::Nested)),
            vec!["not_delegated"]
        );
    }

    #[test]
    fn fixed_standalone_escape_and_allow_flag() {
        let mut facts = base_facts();
        facts.ancestors[2].memory_max = LimitReading::Finite(300_000_000);
        assert_eq!(
            codes(&facts, Some(PlacementKind::Standalone)),
            vec!["parent_limit_escape"]
        );
        // The policy flag (`placement.allow_parent_limit_escape`, D61)
        // permits Standalone and marks the selection so the caller
        // records an event.
        facts.allow_parent_limit_escape = true;
        let sel = select(&facts, Some(PlacementKind::Standalone), false).unwrap();
        assert_eq!(sel.kind, PlacementKind::Standalone);
        assert!(sel.parent_limit_escape_allowed);
        // Without a finite ancestor there is no escape to mark, even
        // with the flag set.
        let mut facts = base_facts();
        facts.allow_parent_limit_escape = true;
        let sel = select(&facts, Some(PlacementKind::Standalone), false).unwrap();
        assert_eq!(sel.kind, PlacementKind::Standalone);
        assert!(!sel.parent_limit_escape_allowed);
    }

    #[test]
    fn fixed_adopt_always_selected() {
        let mut facts = base_facts();
        facts.windows_binary = true;
        facts.cgroup_v2 = false;
        facts.delegated = false;
        let sel = select(&facts, Some(PlacementKind::Adopt), true).unwrap();
        assert_eq!(sel.kind, PlacementKind::Adopt);
        assert!(!sel.forced_in_place_exec);
    }

    #[test]
    fn auto_nested_when_eligible() {
        let sel = select(&base_facts(), None, false).unwrap();
        assert_eq!(sel.kind, PlacementKind::Nested);
    }

    #[test]
    fn auto_standalone_when_no_finite_ancestor_and_not_scope_host() {
        // SP-5 case (a) shape: plain service, no finite ancestor.
        let mut facts = base_facts();
        facts.caller_rel = "/user.slice/user-1000.slice/app.service".to_owned();
        facts.ancestors[0] = ancestor(
            "/user.slice/user-1000.slice/app.service",
            Some("app.service"),
            unlimited(),
            unlimited(),
        );
        facts.delegated = false;
        let sel = select(&facts, None, false).unwrap();
        assert_eq!(sel.kind, PlacementKind::Standalone);
    }

    #[test]
    fn auto_parent_limit_escape_for_service_under_finite_slice() {
        // SP-5 case (b) shape.
        let mut facts = base_facts();
        facts.caller_rel = "/vvtest.slice/inner.slice/app.service".to_owned();
        facts.ancestors = vec![
            ancestor(
                "/vvtest.slice/inner.slice/app.service",
                Some("app.service"),
                unlimited(),
                unlimited(),
            ),
            ancestor(
                "/vvtest.slice/inner.slice",
                Some("inner.slice"),
                unlimited(),
                unlimited(),
            ),
            ancestor(
                "/vvtest.slice",
                Some("vvtest.slice"),
                LimitReading::Finite(314_572_800),
                unlimited(),
            ),
            ancestor("/", None, unlimited(), unlimited()),
        ];
        facts.delegated = false;
        assert_eq!(codes(&facts, None), vec!["parent_limit_escape"]);
    }

    #[test]
    fn auto_scope_caller_refused_with_nested_codes() {
        // SP-5 case (d) shape: Delegate=no scope, only memory controller.
        let mut facts = base_facts();
        facts.delegated = false;
        facts.ancestors[0].controllers = vec!["memory".into()];
        assert_eq!(
            codes(&facts, None),
            vec!["not_delegated", "controller_missing:cpu"]
        );
    }

    #[test]
    fn auto_not_sole_scope_refused() {
        // SP-5 case (e) shape.
        let mut facts = base_facts();
        facts.sole_process = false;
        assert_eq!(codes(&facts, None), vec!["not_sole_process"]);
    }

    #[test]
    fn auto_threaded_refused_first() {
        // SP-5 case (f) shape: caller directly in a threaded cgroup.
        let mut facts = base_facts();
        facts.ancestors[0].cgroup_type = "threaded".to_owned();
        facts.delegated = true;
        // Even with an otherwise Standalone-eligible shape (host not a
        // scope would matter), threaded refuses with the Nested codes.
        assert_eq!(codes(&facts, None), vec!["threaded_cgroup"]);
    }

    #[test]
    fn unreadable_cgroup_type_refuses_nested() {
        let mut facts = base_facts();
        facts.ancestors[0].cgroup_type_readable = false;
        let eval = evaluate_probe(&facts);
        assert!(eval
            .nested_codes
            .contains(&PlacementDiagnostic::DomainMetricsUnavailable));
        assert!(!eval
            .standalone_codes
            .contains(&PlacementDiagnostic::DomainMetricsUnavailable));
    }

    #[test]
    fn unreadable_ancestor_limit_refuses_both_strategies() {
        let mut facts = base_facts();
        facts.ancestors[0].memory_max = LimitReading::Unavailable {
            reason: "memory.max unreadable: test".to_owned(),
        };
        let eval = evaluate_probe(&facts);
        assert!(eval
            .nested_codes
            .contains(&PlacementDiagnostic::DomainMetricsUnavailable));
        assert!(eval
            .standalone_codes
            .contains(&PlacementDiagnostic::DomainMetricsUnavailable));
    }

    #[test]
    fn root_without_type_or_limit_files_is_not_unknown() {
        let mut facts = base_facts();
        let root = facts.ancestors.last_mut().unwrap();
        assert_eq!(root.path_rel, "/");
        root.memory_max = LimitReading::Unavailable {
            reason: "memory.max unreadable: root".to_owned(),
        };
        let eval = evaluate_probe(&facts);
        assert!(!eval
            .nested_codes
            .contains(&PlacementDiagnostic::DomainMetricsUnavailable));
        assert!(!eval
            .standalone_codes
            .contains(&PlacementDiagnostic::DomainMetricsUnavailable));
    }

    #[test]
    fn auto_foreign_owner_refused() {
        let mut facts = base_facts();
        facts.foreign_owner = true;
        assert_eq!(codes(&facts, None), vec!["foreign_owner"]);
    }

    #[test]
    fn auto_windows_binary_refused() {
        // Nested-eligible except the binary: scope rule reports the
        // Nested codes.
        let mut facts = base_facts();
        facts.windows_binary = true;
        assert_eq!(codes(&facts, None), vec!["windows_binary"]);
        // Service caller: Standalone codes carry it instead.
        let mut facts = base_facts();
        facts.caller_rel = "/user.slice/user-1000.slice/app.service".to_owned();
        facts.ancestors[0] = ancestor(
            "/user.slice/user-1000.slice/app.service",
            Some("app.service"),
            unlimited(),
            unlimited(),
        );
        facts.delegated = false;
        facts.windows_binary = true;
        assert_eq!(codes(&facts, None), vec!["windows_binary"]);
    }

    #[test]
    fn auto_cgroup_v1_and_no_systemd_user() {
        let mut facts = base_facts();
        facts.caller_rel = "/user.slice/user-1000.slice/app.service".to_owned();
        facts.ancestors[0] = ancestor(
            "/user.slice/user-1000.slice/app.service",
            Some("app.service"),
            unlimited(),
            unlimited(),
        );
        facts.delegated = false;
        facts.cgroup_v2 = false;
        facts.systemd_user_available = false;
        assert_eq!(
            codes(&facts, Some(PlacementKind::Standalone)),
            vec!["cgroup_v1", "no_systemd_user"]
        );
    }

    #[test]
    fn controller_missing_order_is_memory_then_cpu() {
        let mut facts = base_facts();
        facts.ancestors[0].controllers = vec!["pids".into()];
        assert_eq!(
            codes(&facts, Some(PlacementKind::Nested)),
            vec!["controller_missing:memory", "controller_missing:cpu"]
        );
    }

    #[test]
    fn tracks_pid_forces_in_place_exec_without_changing_placement() {
        let sel = select(&base_facts(), None, true).unwrap();
        assert_eq!(sel.kind, PlacementKind::Nested);
        assert!(sel.forced_in_place_exec);

        let mut facts = base_facts();
        facts.caller_rel = "/user.slice/user-1000.slice/app.service".to_owned();
        facts.ancestors[0] = ancestor(
            "/user.slice/user-1000.slice/app.service",
            Some("app.service"),
            unlimited(),
            unlimited(),
        );
        facts.delegated = false;
        let sel = select(&facts, None, true).unwrap();
        assert_eq!(sel.kind, PlacementKind::Standalone);
        assert!(sel.forced_in_place_exec);
    }

    #[test]
    fn fingerprint_is_filled_from_facts() {
        let mut facts = base_facts();
        facts.ancestors[1].memory_high = LimitReading::Finite(200_000_000);
        facts.ancestors[1].memory_max = LimitReading::Finite(300_000_000);
        let evaluation = evaluate_probe(&facts);
        let fp = &evaluation.fingerprint;
        assert_eq!(fp.nodes.len(), facts.ancestors.len());
        assert_eq!(fp.nodes[0].path, "user.slice/user-1000.slice/session.scope");
        assert_eq!(fp.nodes[0].cgroup_type, "domain");
        assert_eq!(fp.ancestor_limits.len(), 1);
        assert_eq!(
            fp.ancestor_limits[0].memory_max,
            LimitReading::Finite(300_000_000)
        );
        assert!(fp.delegate.delegated);
        assert_eq!(fp.oom_policy, "continue");
        assert!(fp.host_controllers.contains(&"memory".to_string()));
        assert!(fp.sole_process);
        // Admission domains: finite ancestor then host `/`.
        assert_eq!(
            evaluation.admission_domains,
            vec![
                DomainId("/user.slice/user-1000.slice".to_owned()),
                DomainId("/".to_owned())
            ]
        );
        assert_eq!(
            evaluation.host_rel.as_deref(),
            Some("/user.slice/user-1000.slice/session.scope")
        );
    }

    #[test]
    fn mountinfo_parsing() {
        assert!(mountinfo_has_cgroup2(
            "22 30 0:22 / /sys/fs/cgroup rw - cgroup2 cgroup rw,xattr\n"
        ));
        assert!(!mountinfo_has_cgroup2(
            "22 30 0:22 / /sys/fs/cgroup rw - cgroup cgroup rw\n"
        ));
        assert!(!mountinfo_has_cgroup2(""));
    }

    // ---- fake-tree probe tests ------------------------------------------

    struct FakeTree {
        _dir: tempfile::TempDir,
        source: ProbeSource,
    }

    struct NodeSpec {
        rel: &'static str,
        max: &'static str,
        high: &'static str,
        ctype: &'static str,
        controllers: &'static str,
        procs: String,
    }

    /// Build a fake cgroupfs + procfs tree. `nodes` are written innermost
    /// last-to-first irrelevant; every dir gets the writable owner files.
    fn fake_tree(
        nodes: &[NodeSpec],
        systemd: SystemdSource,
        mountinfo: &str,
        windows: bool,
    ) -> FakeTree {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("cgroup2");
        for node in nodes {
            let abs = if node.rel == "/" {
                root.clone()
            } else {
                root.join(node.rel.trim_start_matches('/'))
            };
            fs::create_dir_all(&abs).unwrap();
            for (name, text) in [
                ("memory.max", node.max),
                ("memory.high", node.high),
                ("memory.current", "1024\n"),
                ("cgroup.type", node.ctype),
                ("cgroup.controllers", node.controllers),
                ("cgroup.procs", node.procs.as_str()),
                ("cgroup.subtree_control", ""),
                ("cgroup.kill", ""),
            ] {
                fs::write(abs.join(name), text).unwrap();
            }
        }
        let proc_root = dir.path().join("proc");
        let caller_rel = nodes
            .iter()
            .find(|n| {
                n.procs
                    .split_whitespace()
                    .any(|p| p.parse::<u32>() == Ok(PID))
            })
            .map(|n| n.rel)
            .unwrap_or("/");
        let pdir = proc_root.join(PID.to_string());
        fs::create_dir_all(&pdir).unwrap();
        fs::write(pdir.join("cgroup"), format!("0::{caller_rel}\n")).unwrap();
        fs::write(pdir.join("mountinfo"), mountinfo).unwrap();
        let mnt = dir.path().join("mnt");
        if windows {
            let exe = mnt.join("c/exe.exe");
            fs::create_dir_all(exe.parent().unwrap()).unwrap();
            fs::write(&exe, b"MZ\x90\x00").unwrap();
            #[cfg(unix)]
            std::os::unix::fs::symlink(&exe, pdir.join("exe")).unwrap();
        } else {
            let exe = dir.path().join("real-exe");
            fs::write(&exe, b"\x7fELF").unwrap();
            #[cfg(unix)]
            std::os::unix::fs::symlink(&exe, pdir.join("exe")).unwrap();
        }
        let source = ProbeSource {
            cgroup_root: root,
            proc_root,
            euid: crate::uid(),
            probe_pid: 999_999,
            mnt_prefix: mnt,
            systemd,
        };
        FakeTree { _dir: dir, source }
    }

    const MOUNTINFO_V2: &str =
        "22 30 0:22 / /sys/fs/cgroup rw,nosuid,nodev,noexec - cgroup2 cgroup rw,xattr\n";
    const SCOPE: &str = "/user.slice/user-1000.slice/session.scope";

    fn node(rel: &'static str) -> NodeSpec {
        NodeSpec {
            rel,
            max: "max",
            high: "max",
            ctype: "domain",
            controllers: "cpu memory pids",
            procs: String::new(),
        }
    }

    fn scope_tree(delegate: bool) -> SystemdSource {
        let mut units = BTreeMap::new();
        units.insert(
            "session.scope".to_owned(),
            UnitQuery {
                delegate_yes: delegate,
                delegate_controllers: vec!["cpu".into(), "memory".into(), "pids".into()],
                oom_policy: "continue".to_owned(),
            },
        );
        SystemdSource::Fake {
            running: true,
            units,
        }
    }

    fn scope_nodes(procs: &str) -> Vec<NodeSpec> {
        let mut inner = node(SCOPE);
        inner.procs = procs.to_owned();
        vec![
            inner,
            node("/user.slice/user-1000.slice"),
            node("/user.slice"),
            node("/"),
        ]
    }

    fn probe(
        tree: &FakeTree,
        requested: Option<PlacementKind>,
    ) -> Result<PlacementPlan, Vec<String>> {
        probe_with_source(&tree.source, PID, requested, false, false, &[])
            .map_err(|ds| ds.iter().map(|d| d.code.clone()).collect())
    }

    #[test]
    fn fake_tree_nested_eligible() {
        let procs = format!("{PID}\n");
        let tree = fake_tree(&scope_nodes(&procs), scope_tree(true), MOUNTINFO_V2, false);
        let plan = probe(&tree, None).unwrap();
        assert_eq!(plan.kind, PlacementKind::Nested);
        assert_eq!(plan.host_domain, Some(DomainId(SCOPE.to_owned())));
        assert_eq!(
            plan.control_boundary,
            Some(DomainId(format!("{SCOPE}/vivarium")))
        );
        assert_eq!(plan.host_oom_policy.as_deref(), Some("continue"));
        let fp = plan.fingerprint.expect("fingerprint filled");
        assert!(fp.sole_process);
        assert!(fp.delegate.delegated);
        assert_eq!(fp.nodes.len(), 4);
    }

    #[test]
    fn fingerprint_now_detects_ancestor_limit_change() {
        use vivarium_core::runtime_model::FingerprintField;
        let procs = format!("{PID}\n");
        let mut nodes = scope_nodes(&procs);
        nodes[1].max = "300000000\n";
        let tree = fake_tree(&nodes, scope_tree(true), MOUNTINFO_V2, false);
        let before = fingerprint_now(&tree.source, PID, &[], false).unwrap();
        std::fs::write(
            tree.source
                .cgroup_root
                .join("user.slice/user-1000.slice/memory.max"),
            "400000000\n",
        )
        .unwrap();
        let after = fingerprint_now(&tree.source, PID, &[], false).unwrap();
        let diffs = before.diff(&after);
        assert!(
            diffs.contains(&FingerprintField::AncestorLimit),
            "ancestor memory.max change must diff, got {diffs:?}"
        );
        // Unchanged tree: no diff.
        assert!(after.diff(&after).is_empty());
    }

    #[test]
    fn fake_tree_not_delegated() {
        let procs = format!("{PID}\n");
        let tree = fake_tree(&scope_nodes(&procs), scope_tree(false), MOUNTINFO_V2, false);
        assert_eq!(
            probe(&tree, Some(PlacementKind::Nested)).unwrap_err(),
            vec!["not_delegated"]
        );
        // Auto in a harness scope refuses with the Nested codes (case d).
        assert_eq!(probe(&tree, None).unwrap_err(), vec!["not_delegated"]);
    }

    /// Probe `tree` as Nested with the given delegated roots (the
    /// values forwarded from `placement.delegated_roots`).
    fn probe_nested_with_roots(
        tree: &FakeTree,
        roots: &[PathBuf],
    ) -> Result<PlacementPlan, Vec<String>> {
        probe_with_source(
            &tree.source,
            PID,
            Some(PlacementKind::Nested),
            false,
            false,
            roots,
        )
        .map_err(|ds| ds.iter().map(|d| d.code.clone()).collect())
    }

    #[test]
    fn fake_tree_delegated_roots_input() {
        // A config-style absolute cgroup path at the host (SCOPE)
        // recognizes delegation even though systemd says no (D63);
        // an ancestor root recognizes the host below it as well.
        let procs = format!("{PID}\n");
        for root in [SCOPE, "/user.slice/user-1000.slice"] {
            let tree = fake_tree(&scope_nodes(&procs), scope_tree(false), MOUNTINFO_V2, false);
            let plan = probe_nested_with_roots(&tree, &[PathBuf::from(root)]).unwrap();
            assert_eq!(plan.kind, PlacementKind::Nested, "root {root}");
        }
        // The SP-5 prototype form (filesystem-absolute under the
        // cgroup root) is still accepted.
        let tree = fake_tree(&scope_nodes(&procs), scope_tree(false), MOUNTINFO_V2, false);
        let host_abs = tree.source.cgroup_root.join(SCOPE.trim_start_matches('/'));
        let plan = probe_nested_with_roots(&tree, std::slice::from_ref(&host_abs)).unwrap();
        assert_eq!(plan.kind, PlacementKind::Nested);
        // A filesystem path at or above the cgroup root is not the
        // prototype form: it must not delegate the whole hierarchy
        // (config validation accepts e.g. `/sys` as a cgroup path).
        for parent in [false, true] {
            let tree = fake_tree(&scope_nodes(&procs), scope_tree(false), MOUNTINFO_V2, false);
            let root = &tree.source.cgroup_root;
            let above = if parent {
                root.parent().unwrap().to_path_buf()
            } else {
                root.clone()
            };
            assert_eq!(
                probe_nested_with_roots(&tree, std::slice::from_ref(&above)).unwrap_err(),
                vec!["not_delegated"],
                "root {above:?}"
            );
        }
        // A non-matching root still refuses with `not_delegated`.
        let tree = fake_tree(&scope_nodes(&procs), scope_tree(false), MOUNTINFO_V2, false);
        assert_eq!(
            probe_nested_with_roots(&tree, &[PathBuf::from("/vvtest.slice/other.scope")])
                .unwrap_err(),
            vec!["not_delegated"]
        );
    }

    #[test]
    fn fake_tree_delegated_root_does_not_bypass_unreadable_type() {
        // Fail-closed (691b13a): an unreadable `cgroup.type` refuses
        // Nested even when the host path is a delegated root.
        let procs = format!("{PID}\n");
        let tree = fake_tree(&scope_nodes(&procs), scope_tree(false), MOUNTINFO_V2, false);
        let host_abs = tree.source.cgroup_root.join(SCOPE.trim_start_matches('/'));
        fs::remove_file(host_abs.join("cgroup.type")).unwrap();
        assert_eq!(
            probe_nested_with_roots(&tree, &[PathBuf::from(SCOPE)]).unwrap_err(),
            vec!["domain_metrics_unavailable"]
        );
    }

    #[test]
    fn fake_tree_not_sole_process() {
        let procs = format!("{PID}\n4243\n");
        let tree = fake_tree(&scope_nodes(&procs), scope_tree(true), MOUNTINFO_V2, false);
        assert_eq!(
            probe(&tree, Some(PlacementKind::Nested)).unwrap_err(),
            vec!["not_sole_process"]
        );
    }

    #[test]
    fn fake_tree_threaded_cgroup() {
        let procs = format!("{PID}\n");
        let mut nodes = scope_nodes(&procs);
        nodes[0].ctype = "threaded";
        let tree = fake_tree(&nodes, scope_tree(true), MOUNTINFO_V2, false);
        assert_eq!(
            probe(&tree, Some(PlacementKind::Nested)).unwrap_err(),
            vec!["threaded_cgroup"]
        );
        assert_eq!(probe(&tree, None).unwrap_err(), vec!["threaded_cgroup"]);
    }

    #[test]
    fn fake_tree_controller_missing() {
        let procs = format!("{PID}\n");
        let mut nodes = scope_nodes(&procs);
        nodes[0].controllers = "cpu pids";
        let tree = fake_tree(&nodes, scope_tree(true), MOUNTINFO_V2, false);
        assert_eq!(
            probe(&tree, Some(PlacementKind::Nested)).unwrap_err(),
            vec!["controller_missing:memory"]
        );
    }

    #[test]
    fn fake_tree_foreign_owner() {
        let procs = format!("{PID}\n");
        let mut tree = fake_tree(&scope_nodes(&procs), scope_tree(true), MOUNTINFO_V2, false);
        tree.source.euid = crate::uid() + 1;
        assert_eq!(
            probe(&tree, Some(PlacementKind::Nested)).unwrap_err(),
            vec!["foreign_owner"]
        );
    }

    #[test]
    fn fake_tree_cgroup_v1() {
        let procs = format!("{PID}\n");
        let tree = fake_tree(
            &scope_nodes(&procs),
            scope_tree(true),
            "22 30 0:22 / /sys/fs/cgroup rw - cgroup cgroup rw\n",
            false,
        );
        let err = probe(&tree, Some(PlacementKind::Standalone)).unwrap_err();
        assert!(err.iter().any(|c| c == "cgroup_v1"), "{err:?}");
    }

    #[test]
    fn fake_tree_windows_binary() {
        let procs = format!("{PID}\n");
        let tree = fake_tree(&scope_nodes(&procs), scope_tree(true), MOUNTINFO_V2, true);
        assert_eq!(
            probe(&tree, Some(PlacementKind::Nested)).unwrap_err(),
            vec!["windows_binary"]
        );
    }

    #[test]
    fn fake_tree_parent_limit_escape_and_standalone() {
        // Service under a finite slice (case b shape) refuses auto with
        // parent_limit_escape; without the finite ancestor it is
        // Standalone (case a shape).
        let service_rel = "/vvtest.slice/inner.slice/vvtest-app.service";
        let mk = |finite: bool| {
            let mut svc = node(service_rel);
            svc.procs = format!("{PID}\n");
            let mut slice = node("/vvtest.slice");
            if finite {
                slice.max = "314572800";
            }
            fake_tree(
                &[svc, node("/vvtest.slice/inner.slice"), slice, node("/")],
                SystemdSource::Fake {
                    running: true,
                    units: BTreeMap::new(),
                },
                MOUNTINFO_V2,
                false,
            )
        };
        let tree = mk(true);
        assert_eq!(probe(&tree, None).unwrap_err(), vec!["parent_limit_escape"]);

        let tree = mk(false);
        let plan = probe(&tree, None).unwrap();
        assert_eq!(plan.kind, PlacementKind::Standalone);
        assert_eq!(
            plan.accounting_domain,
            Some(DomainId(service_rel.to_owned()))
        );

        // Selection-level event marker (§2.1 step 4): set only when a
        // finite ancestor is escaped under the allow flag.
        let marker = |tree: &FakeTree, allow: bool| {
            let facts = read_facts(&tree.source, PID, &[], allow).unwrap();
            let evaluation = evaluate_probe(&facts);
            select_placement(None, false, &facts, &evaluation)
                .map(|selection| selection.parent_limit_escape_allowed)
                .unwrap_or(false)
        };
        assert!(!marker(&tree, false));
        assert!(!marker(&tree, true));

        // The allow flag (`placement.allow_parent_limit_escape`, D61)
        // flips the same finite tree to Standalone and marks the
        // selection so the caller records an event.
        let tree = mk(true);
        let plan = probe_with_source(&tree.source, PID, None, false, true, &[]).unwrap();
        assert_eq!(plan.kind, PlacementKind::Standalone);
        assert!(marker(&tree, true));
        assert!(!marker(&tree, false));
    }

    #[test]
    fn fake_tree_no_systemd_user() {
        let service_rel = "/user.slice/user-1000.slice/app.service";
        let mut svc = node(service_rel);
        svc.procs = format!("{PID}\n");
        let tree = fake_tree(
            &[
                svc,
                node("/user.slice/user-1000.slice"),
                node("/user.slice"),
                node("/"),
            ],
            SystemdSource::Fake {
                running: false,
                units: BTreeMap::new(),
            },
            MOUNTINFO_V2,
            false,
        );
        assert_eq!(
            probe(&tree, Some(PlacementKind::Standalone)).unwrap_err(),
            vec!["no_systemd_user"]
        );
    }

    /// SP-5 payload port: runs inside a `vvtest-*` unit (see the
    /// evidence launcher), probes itself, writes a JSON result to
    /// `VVTEST_P2_OUT`, and asserts the expectation from
    /// `VVTEST_P2_EXPECT` (`standalone|nested|adopt|refuse`) plus an
    /// optional `VVTEST_P2_EXPECT_CODE` substring. Modes mirror
    /// `payload_probe.py`: `plain`, `two` (extra sleeper process),
    /// `threaded` (move into a threaded child cgroup first).
    #[test]
    #[ignore = "SP-5 real-cgroup payload: run inside a transient vvtest-* unit via the evidence launcher; D78 isolation required"]
    fn sp5_payload_in_unit() {
        use super::super::{PlacementContext, PlatformBackend};
        use crate::platform::LinuxBackend;
        use std::io::Write as _;

        let mode = std::env::var("VVTEST_P2_MODE").unwrap_or_else(|_| "plain".into());
        let out =
            std::env::var("VVTEST_P2_OUT").expect("VVTEST_P2_OUT must be set by the launcher");
        let expect = std::env::var("VVTEST_P2_EXPECT")
            .expect("VVTEST_P2_EXPECT must be set by the launcher");
        let expect_code = std::env::var("VVTEST_P2_EXPECT_CODE").unwrap_or_default();
        let placement = std::env::var("VVTEST_P2_PLACEMENT").unwrap_or_else(|_| "auto".into());

        let mut sleeper: Option<std::process::Child> = None;
        if mode == "two" {
            sleeper = Some(
                Command::new("sleep")
                    .arg("15")
                    .spawn()
                    .expect("spawn sleeper in same cgroup"),
            );
            std::thread::sleep(Duration::from_millis(300));
        }
        if mode == "threaded" {
            let rel = fs::read_to_string("/proc/self/cgroup").expect("self cgroup");
            let rel = rel
                .lines()
                .find_map(|l| l.strip_prefix("0::"))
                .expect("cgroup v2 path")
                .to_owned();
            let cg = format!("{}{rel}", crate::cgroup::MOUNT);
            let thr = format!("{cg}/thr");
            let _ = fs::create_dir(&thr);
            let _ = fs::write(format!("{thr}/cgroup.type"), "threaded");
            if fs::read_to_string(format!("{thr}/cgroup.type"))
                .is_ok_and(|t| t.trim() == "threaded")
            {
                let _ = fs::write(
                    format!("{thr}/cgroup.procs"),
                    format!("{}", std::process::id()),
                );
            }
        }

        let state = std::env::temp_dir().join(format!("vvtest-p2pl-{}", std::process::id()));
        let backend = LinuxBackend::with_pane_executable(&state, std::env::current_exe().unwrap())
            .expect("backend in private temp state dir");
        let requested = match placement.as_str() {
            "standalone" => Some(PlacementKind::Standalone),
            "nested" => Some(PlacementKind::Nested),
            "adopt" => Some(PlacementKind::Adopt),
            _ => None,
        };
        let result = backend.placement().probe(&PlacementContext {
            pid: std::process::id(),
            requested,
            tracks_pid: false,
            allow_parent_limit_escape: false,
            delegated_roots: Vec::new(),
            accepts_vivarium_kill: false,
            accepts_scope_termination: false,
        });

        if let Some(mut child) = sleeper {
            let _ = child.kill();
            let _ = child.wait();
        }

        let (kind, codes, plan_json) = match &result {
            Ok(plan) => (
                format!("{:?}", plan.kind),
                Vec::new(),
                serde_json::json!({
                    "kind": format!("{:?}", plan.kind),
                    "host_domain": plan.host_domain.as_ref().map(|d| d.as_str()),
                    "control_boundary": plan.control_boundary.as_ref().map(|d| d.as_str()),
                    "accounting_domain": plan.accounting_domain.as_ref().map(|d| d.as_str()),
                    "admission_domains": plan.admission_domains.iter().map(|d| d.as_str()).collect::<Vec<_>>(),
                    "host_oom_policy": plan.host_oom_policy.as_deref(),
                    "forced_in_place_exec": plan.forced_in_place_exec,
                    "fingerprint": plan.fingerprint.as_ref(),
                }),
            ),
            Err(ds) => (
                "refuse".to_owned(),
                ds.iter().map(|d| d.code.clone()).collect::<Vec<_>>(),
                serde_json::Value::Null,
            ),
        };
        let record = serde_json::json!({
            "mode": mode,
            "placement": placement,
            "pid": std::process::id(),
            "result_kind": kind,
            "codes": codes,
            "plan": plan_json,
        });
        let mut file = fs::File::create(&out).expect("write result json");
        file.write_all(serde_json::to_string_pretty(&record).unwrap().as_bytes())
            .unwrap();
        let _ = fs::remove_dir_all(&state);

        let normalized = kind.to_lowercase();
        let matched = match expect.as_str() {
            "refuse" => normalized == "refuse",
            other => normalized == other,
        };
        assert!(
            matched,
            "expected {expect}, got {normalized} codes={codes:?}"
        );
        if !expect_code.is_empty() {
            assert!(
                codes.iter().any(|c| c == &expect_code),
                "expected code {expect_code} in {codes:?}"
            );
        }
    }
}
