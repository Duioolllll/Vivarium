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

use std::path::PathBuf;

use vivarium_core::runtime_model::PlacementDiagnostic;

use super::{Diagnostic, DomainId, PlacementKind, PlacementPlan};

#[cfg(test)]
use std::collections::BTreeMap;
#[cfg(test)]
use vivarium_core::runtime_model::LimitReading;
#[cfg(test)]
use std::fs;
#[cfg(test)]
use std::process::Command;
#[cfg(test)]
use std::time::Duration;


mod evaluate;
mod facts;

pub use evaluate::{
    AncestorFacts, ProbeEvaluation, ProbeFacts, Selection, evaluate_probe, select_placement,
};
pub use facts::{
    ProbeSource, SYSTEMCTL_TIMEOUT, SystemdSource, UnitQuery, mountinfo_has_cgroup2, read_facts,
};

use evaluate::build_plan;

fn diag(code: &str) -> Diagnostic {
    Diagnostic {
        code: code.to_owned(),
    }
}

fn diags(codes: &[PlacementDiagnostic]) -> Vec<Diagnostic> {
    codes.iter().map(|d| diag(&d.code())).collect()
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
