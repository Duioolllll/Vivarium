//! Pure §2.6 evaluation, §2.1 selection, and plan building over
//! plain probe facts (no IO).

use vivarium_core::runtime_model::{
    AncestorLimit, DelegateState, FingerprintNode, LimitReading, PlacementDiagnostic,
    PlacementFingerprint,
};

use super::{DomainId, PlacementKind, PlacementPlan};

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

pub(super) fn build_plan(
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

