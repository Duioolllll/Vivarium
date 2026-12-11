//! Platform backend boundary (D71, PLATFORM_BACKEND.md §3).
//!
//! Five OS-facing traits (`ResourceDomainBackend`, `ProcessCatalog`,
//! `PlacementProber`, `TerminalBackend`, `LaunchBackend`) plus the
//! neutral DTOs they exchange. The Linux implementation delegates to
//! the existing `cgroup`/`procfs`/`ownership`/`tmux`/`doctor` modules;
//! `LinuxPlatform` keeps its v0.1 inherent launch/control logic, which
//! the core `Platform` adapter (step 4) delegates to unchanged.
//!
//! Unavailable readings are `Metric::Unavailable`, never 0 and never
//! "unlimited" guessed from a missing file (§2.11).

pub mod adapter;

#[cfg(feature = "fake-backend")]
pub mod fake;

mod linux_launch;
mod linux_placement;
mod linux_processes;
mod linux_resources;
mod linux_terminal;
pub mod placement;
mod types;

use linux_processes::identity_of;
use linux_resources::{apply_limits_pinned, domain_abs, is_placement_changed, pinned_domain};
#[cfg(test)]
use linux_resources::{
    create_domain_at, freeze_pinned, kill_tree_pinned, pressure_sample_at, read_core_limits,
    reclaim_pinned, remove_domain_pinned, rollback_created_dir,
};

pub use types::{
    AdmissionDomainSnapshot, BackendCapabilities, CreateDomainRequest, CreateTerminalRequest,
    Diagnostic, DomainId, DomainLimits, DomainPressureSample, DomainToken, DomainUsage,
    EffectiveLimits, KillOutcome, LaunchBackend, LaunchKind, LaunchedWorkload, PlacementContext,
    PlacementKind, PlacementPlan, PlacementProber, PlatformBackend, PreparedPlacement,
    PressureKind, ProcessCatalog, ProcessIdentity, ProcessSignal, ResourceDomainBackend,
    SpawnRequest, TerminalBackend, TerminalSessionId,
};

#[cfg(test)]
use vivarium_core::{Metric, PlatformError};

#[cfg(test)]
use crate::cgroup;
#[cfg(test)]
use crate::other;
#[cfg(test)]
use std::fs;
#[cfg(test)]
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;
#[cfg(test)]
use vivarium_core::AgentId;

use crate::platform::LinuxBackend;

// ---------------------------------------------------------------------------
// Linux implementation: trait-level delegation to the existing modules.
// The v0.1 agent/record control paths (launch_agent, terminate, ...)
// stay on LinuxPlatform itself and are reached by the core adapter.

#[cfg(test)]
mod contract_tests {
    use super::*;
    use crate::platform::LinuxBackend;
    use vivarium_core::runtime_model::PlatformCapability;

    /// Shared backend contract (PLATFORM_BACKEND §3): checks that are
    /// safe on any host — no units, no cgroup writes (placement
    /// prepare runs with default limits, which is a no-op).
    fn run_backend_contract<B: PlatformBackend>(make: impl Fn() -> B) {
        let backend = make();
        let boot = backend.processes().boot_id().expect("boot id");
        assert!(!boot.is_empty(), "boot id must be reported");
        assert_eq!(
            backend.processes().boot_id().unwrap(),
            boot,
            "boot id stable"
        );

        let host = backend.resources().host_memory().expect("host memory");
        assert!(host.total > 0, "host total reported");
        assert!(host.available <= host.total, "available within total");

        let _ = backend
            .resources()
            .pressure(PressureKind::Memory)
            .expect("host pressure call succeeds (metric may be unavailable)");

        assert!(
            backend
                .resources()
                .capabilities()
                .supported(PlatformCapability::ProcessStartIdentity),
            "process start identity must be supported"
        );

        assert_eq!(
            backend.processes().identity(0).unwrap(),
            None,
            "pid 0 has no identity"
        );

        // Auto probe: a backend may plan a placement or refuse with
        // frozen diagnostic codes (the Linux prober refuses e.g. a
        // non-sole harness-scope caller); both shapes are contractual.
        // When a plan is produced, prepare with default limits (a no-op
        // write) must succeed and name a domain. Nested plans are not
        // prepared by the Linux backend yet (probe-only stage), so the
        // prepare check applies to Standalone/Adopt plans.
        match backend.placement().probe(&PlacementContext {
            pid: std::process::id(),
            requested: None,
            tracks_pid: false,
            allow_parent_limit_escape: false,
            delegated_roots: Vec::new(),
            accepts_vivarium_kill: false,
            accepts_scope_termination: false,
        }) {
            Ok(plan) => {
                assert!(plan.kind != PlacementKind::Nested || plan.fingerprint.is_some());
                if plan.kind == PlacementKind::Standalone {
                    let prepared = backend
                        .placement()
                        .prepare(&plan, &DomainLimits::default())
                        .expect("prepare with default limits");
                    assert!(!prepared.domain.as_str().is_empty());
                }
            }
            Err(diagnostics) => {
                assert!(!diagnostics.is_empty(), "refusal carries codes");
                for diagnostic in &diagnostics {
                    assert!(
                        vivarium_core::runtime_model::PlacementDiagnostic::from_code(
                            &diagnostic.code
                        )
                        .is_some(),
                        "backend diagnostic must be a frozen code: {}",
                        diagnostic.code
                    );
                }
            }
        }
    }

    #[test]
    fn linux_backend_contract_safe_subset() {
        let dir = tempfile::tempdir().unwrap();
        run_backend_contract(|| {
            LinuxBackend::with_pane_executable(
                dir.path().join("p"),
                std::env::current_exe().unwrap(),
            )
            .unwrap()
        });
    }

    /// Test slice `MemoryMax` (512 MiB), as in tests/platform.rs.
    const TEST_SLICE_MAX_BYTES: &str = "536870912";

    fn test_slice_name() -> String {
        let salt = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        // `_` inside the unique part: each `-` is a systemd slice parent
        // level, so a dashed suffix leaves an empty per-run parent slice.
        format!("vvtest-p2backend-{}_{salt:x}.slice", std::process::id())
    }

    fn slice_control_group(name: &str) -> Option<String> {
        let output = std::process::Command::new("systemctl")
            .args(["--user", "show", "-p", "ControlGroup", "--value", name])
            .output()
            .ok()?;
        let group = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        (!group.is_empty()).then_some(group)
    }

    /// Create a transient `vvtest-*` slice (D78/D93): no unit file, no
    /// daemon-reload. Stopped (with its peak printed) by `SliceGuard`.
    fn start_test_slice(name: &str) {
        let output = std::process::Command::new("busctl")
            .args([
                "--user",
                "call",
                "org.freedesktop.systemd1",
                "/org/freedesktop/systemd1",
                "org.freedesktop.systemd1.Manager",
                "StartTransientUnit",
                "ssa(sv)a(sa(sv))",
                name,
                "fail",
                "2",
                "MemoryMax",
                "t",
                TEST_SLICE_MAX_BYTES,
                "MemorySwapMax",
                "t",
                "0",
                "0",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "transient slice {name} not started: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        // ControlGroup is reported before the cgroup directory exists;
        // wait until memory.peak (only present in a realized cgroup) reads.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let ready = slice_control_group(name).is_some_and(|group| {
                std::fs::read_to_string(
                    std::path::Path::new(cgroup::MOUNT)
                        .join(group.trim_start_matches('/'))
                        .join("memory.peak"),
                )
                .is_ok()
            });
            if ready {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "slice {name} cgroup not observed"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    struct SliceGuard(String);

    impl SliceGuard {
        fn new(name: String) -> Self {
            start_test_slice(&name);
            Self(name)
        }
    }

    impl Drop for SliceGuard {
        fn drop(&mut self) {
            if let Some(group) = slice_control_group(&self.0) {
                let peak = std::fs::read_to_string(
                    std::path::Path::new(cgroup::MOUNT)
                        .join(group.trim_start_matches('/'))
                        .join("memory.peak"),
                );
                if let Ok(peak) = peak {
                    println!(
                        "VVTEST_SLICE_PEAK slice={} peak_bytes={} max_bytes={}",
                        self.0,
                        peak.trim(),
                        TEST_SLICE_MAX_BYTES
                    );
                }
            }
            let _ = std::process::Command::new("systemctl")
                .args(["--user", "stop", &self.0])
                .output();
        }
    }

    /// The real `vivarium-pane` binary built alongside this test binary.
    /// Cargo also builds a libtest-harness copy named `vivarium_pane-<hash>`
    /// under `build/.../out/`; that copy rejects `--vivarium-pane`, so it
    /// must never be selected. The test binary itself likewise cannot
    /// dispatch `pane_entrypoint`. Fall back to `current_exe` only if no
    /// real pane binary is found (fails the launch loudly).
    fn pane_executable() -> std::path::PathBuf {
        let exe = std::env::current_exe().unwrap();
        if let Some(dir) = exe.parent() {
            let exact = |base: &std::path::Path| {
                let candidate = base.join("vivarium-pane");
                candidate.is_file().then_some(candidate)
            };
            if let Some(found) = exact(dir) {
                return found;
            }
            if dir.file_name().is_some_and(|n| n == "deps") {
                if let Some(found) = dir.parent().and_then(exact) {
                    return found;
                }
            }
            // Shared-target layout: walk up to the `debug` profile dir; the
            // real binary is `<profile>/vivarium-pane`.
            for anc in dir.ancestors() {
                if anc.file_name().is_some_and(|n| n == "debug") {
                    if let Some(found) = exact(anc) {
                        return found;
                    }
                    break;
                }
            }
        }
        if let Some(path) = std::env::var_os("CARGO_BIN_EXE_vivarium-pane") {
            let path = std::path::PathBuf::from(path);
            if path.is_file() {
                return path;
            }
        }
        exe
    }

    #[test]
    #[ignore = "needs tmux + a delegated systemd scope; D78 isolation (vvtest-*) required — run manually on a disposable host"]
    fn linux_terminal_contract_full() {
        let slice = test_slice_name();
        let _slice_guard = SliceGuard::new(slice.clone());
        let dir = tempfile::tempdir().unwrap();
        let backend = LinuxBackend::with_pane_executable_and_slice(
            dir.path().join("p"),
            pane_executable(),
            slice.clone(),
        )
        .unwrap();
        let session = backend
            .terminal()
            .create_session(&CreateTerminalRequest {
                agent: AgentId("vvtest-backend-contract".to_owned()),
                owner_nonce_hex: "00".repeat(32),
                cwd: dir.path().to_path_buf(),
                // Not "true": the workload must stay alive for the
                // identity/capture/destroy assertions below.
                command: vec!["sleep".to_owned(), "30".to_owned()],
                env: Vec::new(),
            })
            .unwrap();
        assert!(backend
            .terminal()
            .session_identity(&session)
            .unwrap()
            .is_some());
        let _ = backend.terminal().capture(&session, 10).unwrap();
        backend.terminal().destroy_session(&session).unwrap();
    }

    #[test]
    #[ignore = "creates a real cgroup under the host hierarchy; D78 isolation required — run manually on a disposable host"]
    fn linux_create_domain_contract() {
        let slice = test_slice_name();
        let _slice_guard = SliceGuard::new(slice.clone());
        let dir = tempfile::tempdir().unwrap();
        let backend = LinuxBackend::with_pane_executable_and_slice(
            dir.path().join("p"),
            pane_executable(),
            slice.clone(),
        )
        .unwrap();
        // The domain must live under the configured slice: remove_domain
        // refuses domains whose path has no slice component, so parent on
        // the slice's real ControlGroup (systemd inserts the dash-prefix
        // parent slices, so `<manager>/<leaf>` alone is not the cgroup path).
        let slice_group =
            slice_control_group(&slice).expect("test slice ControlGroup (systemd --user required)");
        let parent = DomainId(slice_group);
        let id = backend
            .resources()
            .create_domain(&CreateDomainRequest {
                parent: Some(parent),
                name: "vvtest-domain".to_owned(),
                limits: DomainLimits::default(),
            })
            .unwrap();
        assert!(
            id.as_str().contains(&slice),
            "domain {id:?} is not under the test slice {slice}"
        );
        backend.resources().remove_domain(&id).unwrap();
    }

    fn nested_plan(kill: bool, scope: bool) -> PlacementPlan {
        PlacementPlan {
            kind: PlacementKind::Nested,
            host_domain: Some(DomainId("/".to_owned())),
            control_boundary: Some(DomainId("/vivarium".to_owned())),
            admission_domains: Vec::new(),
            accounting_domain: Some(DomainId("/vivarium/workload".to_owned())),
            host_oom_policy: Some("continue".to_owned()),
            fingerprint: None,
            forced_in_place_exec: false,
            accepts_vivarium_kill: kill,
            accepts_scope_termination: scope,
            probe_pid: std::process::id(),
            probe_requested: Some(PlacementKind::Nested),
            probe_tracks_pid: false,
            probe_allow_parent_limit_escape: false,
            probe_delegated_roots: Vec::new(),
        }
    }

    #[test]
    fn pressure_sample_one_unreadable_limit_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let domain = DomainId("/fake".to_owned());
        // Finite max, high file missing: must be Unavailable, never the
        // finite max masquerading as the effective limit.
        fs::write(root.join("memory.max"), "1048576\n").unwrap();
        fs::write(root.join("memory.current"), "100\n").unwrap();
        fs::write(root.join("memory.events"), "").unwrap();
        let sample = pressure_sample_at(root, &domain);
        assert_eq!(sample.effective_limit_bytes, Metric::Unavailable);
        // Unlimited max + missing high: still Unavailable, not Value(MAX).
        fs::write(root.join("memory.max"), "max\n").unwrap();
        let sample = pressure_sample_at(root, &domain);
        assert_eq!(sample.effective_limit_bytes, Metric::Unavailable);
        // Both present and unlimited: documented Value(MAX) sentinel.
        fs::write(root.join("memory.high"), "max\n").unwrap();
        let sample = pressure_sample_at(root, &domain);
        assert_eq!(sample.effective_limit_bytes, Metric::Value(u64::MAX));
        // Both finite: the smaller wins.
        fs::write(root.join("memory.max"), "2048\n").unwrap();
        fs::write(root.join("memory.high"), "1024\n").unwrap();
        let sample = pressure_sample_at(root, &domain);
        assert_eq!(sample.effective_limit_bytes, Metric::Value(1024));
    }

    #[test]
    fn read_core_limits_propagates_errors_instead_of_unlimited() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // Absent knobs read as unset (controller inactive), not errors.
        let limits = read_core_limits(root).unwrap();
        assert_eq!(limits.memory_max_bytes, None);
        // "max" is unlimited; a finite value round-trips.
        fs::write(root.join("memory.max"), "max\n").unwrap();
        fs::write(root.join("memory.high"), "2048\n").unwrap();
        let limits = read_core_limits(root).unwrap();
        assert_eq!(limits.memory_max_bytes, None);
        assert_eq!(limits.memory_high_bytes, Some(2048));
        // Garbage content is an error, never silently unlimited.
        fs::write(root.join("memory.max"), "garbage\n").unwrap();
        assert!(read_core_limits(root).is_err());
        fs::write(root.join("memory.max"), "max\n").unwrap();
        fs::write(root.join("cpu.weight"), "heavy\n").unwrap();
        assert!(read_core_limits(root).is_err());
    }

    #[test]
    fn admission_snapshot_honours_requested_domains() {
        let dir = tempfile::tempdir().unwrap();
        let backend = LinuxBackend::with_pane_executable(
            dir.path().join("p"),
            std::env::current_exe().unwrap(),
        )
        .unwrap();
        // A request naming only a bogus domain comes back empty — the
        // requested list scopes the result (trait contract), it is not
        // a hint the backend may ignore for a full walk plus host.
        let bogus = backend
            .resources()
            .admission_snapshot(&[DomainId("/vvtest-no-such-domain".to_owned())])
            .unwrap();
        assert!(
            bogus.is_empty(),
            "bogus-only request must scope to empty, got {} snapshots",
            bogus.len()
        );
        // Requesting "/" yields exactly the host snapshot.
        let host_only = backend
            .resources()
            .admission_snapshot(&[DomainId("/".to_owned())])
            .unwrap();
        assert_eq!(host_only.len(), 1);
        assert_eq!(host_only[0].domain.as_str(), "/");
        // Empty request keeps the legacy full walk (host present).
        let all = backend.resources().admission_snapshot(&[]).unwrap();
        assert!(all.iter().any(|s| s.domain.as_str() == "/"));
    }

    #[test]
    fn prepare_refuses_nested_memory_max_without_full_consent() {
        let dir = tempfile::tempdir().unwrap();
        let backend = LinuxBackend::with_pane_executable(
            dir.path().join("p"),
            std::env::current_exe().unwrap(),
        )
        .unwrap();
        let limits = DomainLimits {
            memory_max_bytes: Some(1024 * 1024),
            ..DomainLimits::default()
        };
        for (kill, scope) in [(false, false), (true, false), (false, true)] {
            let err = backend
                .placement()
                .prepare(&nested_plan(kill, scope), &limits)
                .unwrap_err();
            assert_eq!(
                err.iter().map(|d| d.code.as_str()).collect::<Vec<_>>(),
                vec!["hard_limit_not_accepted"],
                "consent kill={kill} scope={scope} must refuse a Nested memory.max"
            );
            #[cfg(feature = "fake-backend")]
            {
                use crate::backend::fake::FakeBackend;
                let fake = FakeBackend::new();
                let ferr = fake
                    .placement()
                    .prepare(&nested_plan(kill, scope), &limits)
                    .unwrap_err();
                assert_eq!(
                    ferr.iter().map(|d| d.code.as_str()).collect::<Vec<_>>(),
                    vec!["hard_limit_not_accepted"],
                    "fake consent kill={kill} scope={scope}"
                );
            }
        }
        // Full consent passes the D77 gate (then hits the existing
        // not-implemented refusal, as before).
        let err = backend
            .placement()
            .prepare(&nested_plan(true, true), &limits)
            .unwrap_err();
        assert_eq!(
            err.iter().map(|d| d.code.as_str()).collect::<Vec<_>>(),
            vec!["nested_prepare_not_implemented"]
        );
    }

    fn spawn_request(kind: LaunchKind) -> SpawnRequest {
        SpawnRequest {
            domain: DomainId("/".to_owned()),
            agent: AgentId("vvtest-item7".to_owned()),
            owner_nonce_hex: String::new(),
            cwd: std::env::temp_dir(),
            command: vec!["/bin/true".to_owned()],
            env: Vec::new(),
            kind,
        }
    }

    #[test]
    fn exec_in_place_rejects_wrong_kind() {
        let dir = tempfile::tempdir().unwrap();
        let backend = LinuxBackend::with_pane_executable(
            dir.path().join("p"),
            std::env::current_exe().unwrap(),
        )
        .unwrap();
        let err = backend
            .launch()
            .exec_in_place(&spawn_request(LaunchKind::Terminal))
            .unwrap_err();
        assert!(
            err.to_string().contains("InPlaceExec"),
            "kind mismatch must be refused by kind, got: {err}"
        );
    }

    #[test]
    fn adopt_prepare_refused() {
        let dir = tempfile::tempdir().unwrap();
        let backend = LinuxBackend::with_pane_executable(
            dir.path().join("p"),
            std::env::current_exe().unwrap(),
        )
        .unwrap();
        let mut plan = nested_plan(false, false);
        plan.kind = PlacementKind::Adopt;
        plan.fingerprint = None;
        let err = backend
            .placement()
            .prepare(&plan, &DomainLimits::default())
            .unwrap_err();
        assert_eq!(
            err.iter().map(|d| d.code.as_str()).collect::<Vec<_>>(),
            vec!["adopt_prepare_refused"]
        );
    }

    #[cfg(feature = "fake-backend")]
    #[test]
    fn fake_env_and_kind_refusals() {
        use crate::backend::fake::FakeBackend;
        let fake = FakeBackend::new();
        let mut req = spawn_request(LaunchKind::Terminal);
        req.env = vec![("VVTEST_X".to_owned(), "1".to_owned())];
        let err = fake.launch().spawn(&req).unwrap_err();
        assert!(
            err.to_string().contains("env"),
            "spawn env must refuse: {err}"
        );
        let err = fake
            .launch()
            .exec_in_place(&spawn_request(LaunchKind::DaemonSpawn))
            .unwrap_err();
        assert!(
            err.to_string().contains("InPlaceExec"),
            "fake exec_in_place kind must refuse: {err}"
        );
        let session_err = fake
            .terminal()
            .create_session(&CreateTerminalRequest {
                agent: AgentId("vvtest-item7".to_owned()),
                owner_nonce_hex: "00".repeat(32),
                cwd: std::env::temp_dir(),
                command: vec!["true".to_owned()],
                env: vec![("VVTEST_X".to_owned(), "1".to_owned())],
            })
            .unwrap_err();
        assert!(
            session_err.to_string().contains("env"),
            "create_session env must refuse: {session_err}"
        );
    }

    #[test]
    fn prepare_rejects_plan_naming_nonexistent_domain() {
        // Even with default limits, prepare must pin-verify the plan
        // domain instead of blindly accepting a stale plan.
        let dir = tempfile::tempdir().unwrap();
        let backend = LinuxBackend::with_pane_executable(
            dir.path().join("p"),
            std::env::current_exe().unwrap(),
        )
        .unwrap();
        let mut plan = nested_plan(false, false);
        plan.kind = PlacementKind::Standalone;
        plan.accounting_domain = Some(DomainId("/vvtest-nonexistent-domain".to_owned()));
        plan.control_boundary = None;
        plan.fingerprint = None;
        let err = backend
            .placement()
            .prepare(&plan, &DomainLimits::default())
            .unwrap_err();
        assert_eq!(
            err.iter().map(|d| d.code.as_str()).collect::<Vec<_>>(),
            vec!["invalid_domain"]
        );
    }

    #[test]
    fn trait_ops_refuse_domains_outside_control_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let backend = LinuxBackend::with_pane_executable(
            dir.path().join("p"),
            std::env::current_exe().unwrap(),
        )
        .unwrap();
        let root = DomainId("/".to_owned());
        let limits = DomainLimits {
            memory_max_bytes: Some(1024 * 1024),
            ..DomainLimits::default()
        };
        let err = backend
            .resources()
            .apply_limits(&root, &limits)
            .unwrap_err();
        assert!(
            err.to_string().contains("outside control boundary"),
            "apply_limits(/) must refuse by boundary, got: {err}"
        );
        let err = backend.resources().kill_tree(&root).unwrap_err();
        assert!(
            err.to_string().contains("outside control boundary"),
            "kill_tree(/) must refuse by boundary, got: {err}"
        );
        let err = backend
            .resources()
            .create_domain(&CreateDomainRequest {
                parent: None,
                name: "vvtest-boundary".to_owned(),
                limits: DomainLimits::default(),
            })
            .unwrap_err();
        assert!(
            err.to_string().contains("outside control boundary"),
            "create_domain at cgroup root must refuse by boundary, got: {err}"
        );
    }

    /// Dirfd-pinned write/kill refusal on a temp-dir fake cgroup tree:
    /// the domain directory is replaced between the pinned open and the
    /// write, and every writing operation must refuse with
    /// `placement_changed:inode` without touching the replacement.
    mod pinned_tests {
        use super::*;

        const MIB: u64 = 1024 * 1024;

        fn fake_domain(root: &Path) -> PathBuf {
            let dom = root.join(cgroup::VIVARIUM_SLICE).join("agent-a.scope");
            fs::create_dir_all(dom.join("sub")).unwrap();
            for (name, text) in [
                ("memory.max", "max"),
                ("memory.high", "max"),
                ("memory.current", "1000"),
                ("memory.reclaim", ""),
                ("cgroup.kill", ""),
                ("cgroup.freeze", "0"),
                ("cgroup.events", "populated 0\nfrozen 0\n"),
                ("cgroup.procs", "4242\n"),
                ("cgroup.subtree_control", ""),
            ] {
                fs::write(dom.join(name), text).unwrap();
            }
            fs::write(dom.join("sub/cgroup.procs"), "777\n").unwrap();
            dom
        }

        fn replace_domain(abs: &Path) -> PathBuf {
            let old = abs.with_extension("old");
            fs::rename(abs, &old).unwrap();
            fs::create_dir(abs).unwrap();
            for (name, text) in [
                ("memory.max", "max"),
                ("memory.high", "max"),
                ("memory.current", "1000"),
                ("memory.reclaim", ""),
                ("cgroup.kill", ""),
                ("cgroup.freeze", "0"),
                ("cgroup.events", "populated 0\nfrozen 0\n"),
                ("cgroup.procs", "4242\n"),
                ("cgroup.subtree_control", ""),
            ] {
                fs::write(abs.join(name), text).unwrap();
            }
            old
        }

        fn assert_placement_changed<T: std::fmt::Debug>(result: &Result<T, PlatformError>) {
            let err = result.as_ref().unwrap_err();
            assert!(
                err.to_string().contains("placement_changed:inode"),
                "expected placement_changed:inode refusal, got {err}"
            );
        }

        #[test]
        fn apply_limits_refuses_replaced_directory() {
            let dir = tempfile::tempdir().unwrap();
            let abs = fake_domain(dir.path());
            let pinned = pinned_domain(&abs).unwrap();
            let old = replace_domain(&abs);
            let limits = DomainLimits {
                memory_max_bytes: Some(MIB),
                ..DomainLimits::default()
            };
            assert_placement_changed(&apply_limits_pinned(&pinned, &abs, &limits));
            // Neither the replacement nor the replaced directory was written.
            assert_eq!(fs::read_to_string(abs.join("memory.max")).unwrap(), "max");
            assert_eq!(fs::read_to_string(old.join("memory.max")).unwrap(), "max");
        }

        #[test]
        fn apply_limits_succeeds_when_unchanged() {
            let dir = tempfile::tempdir().unwrap();
            let abs = fake_domain(dir.path());
            let pinned = pinned_domain(&abs).unwrap();
            let limits = DomainLimits {
                memory_max_bytes: Some(MIB),
                ..DomainLimits::default()
            };
            let effective = apply_limits_pinned(&pinned, &abs, &limits).unwrap();
            assert_eq!(effective.effective.memory_max_bytes, Some(MIB));
            assert_eq!(
                fs::read_to_string(abs.join("memory.max")).unwrap(),
                MIB.to_string()
            );
        }

        #[test]
        fn kill_tree_refuses_replaced_directory() {
            let dir = tempfile::tempdir().unwrap();
            let abs = fake_domain(dir.path());
            let pinned = pinned_domain(&abs).unwrap();
            replace_domain(&abs);
            assert_placement_changed(&kill_tree_pinned(&pinned, &abs));
            assert_eq!(fs::read_to_string(abs.join("cgroup.kill")).unwrap(), "");
        }

        #[test]
        fn kill_tree_succeeds_when_unchanged() {
            let dir = tempfile::tempdir().unwrap();
            let abs = fake_domain(dir.path());
            let pinned = pinned_domain(&abs).unwrap();
            let outcome = kill_tree_pinned(&pinned, &abs).unwrap();
            assert_eq!(fs::read_to_string(abs.join("cgroup.kill")).unwrap(), "1");
            assert_eq!(outcome.descendants_left, 2);
        }

        #[test]
        fn reclaim_refuses_replaced_directory() {
            let dir = tempfile::tempdir().unwrap();
            let abs = fake_domain(dir.path());
            let pinned = pinned_domain(&abs).unwrap();
            replace_domain(&abs);
            assert_placement_changed(&reclaim_pinned(&pinned, &abs, 512));
            assert_eq!(fs::read_to_string(abs.join("memory.reclaim")).unwrap(), "");
        }

        #[test]
        fn reclaim_succeeds_when_unchanged() {
            let dir = tempfile::tempdir().unwrap();
            let abs = fake_domain(dir.path());
            let pinned = pinned_domain(&abs).unwrap();
            // The fake memory.current never changes, so freed reads back 0.
            assert_eq!(
                reclaim_pinned(&pinned, &abs, 512).unwrap(),
                Metric::Value(0)
            );
        }

        #[test]
        fn freeze_refuses_replaced_directory() {
            let dir = tempfile::tempdir().unwrap();
            let abs = fake_domain(dir.path());
            let pinned = pinned_domain(&abs).unwrap();
            replace_domain(&abs);
            assert_placement_changed(&freeze_pinned(&pinned, &abs, true));
            assert_eq!(fs::read_to_string(abs.join("cgroup.freeze")).unwrap(), "0");
        }

        #[test]
        fn remove_refuses_replaced_directory() {
            let dir = tempfile::tempdir().unwrap();
            let abs = fake_domain(dir.path());
            let pinned = pinned_domain(&abs).unwrap();
            replace_domain(&abs);
            assert_placement_changed(&remove_domain_pinned(
                &pinned,
                &abs,
                &dir.path().join(cgroup::VIVARIUM_SLICE),
            ));
            assert!(abs.is_dir(), "replacement directory must survive");
        }

        #[test]
        fn remove_refuses_domain_outside_boundary_even_with_slice_component() {
            // The old check only asked whether some component equals the
            // slice name; a lookalike tree elsewhere must now refuse by
            // real path prefix and survive untouched.
            let dir = tempfile::tempdir().unwrap();
            let other_root = dir.path().join("other");
            let abs = fake_domain(&other_root);
            let pinned = pinned_domain(&abs).unwrap();
            let boundary = dir.path().join(cgroup::VIVARIUM_SLICE);
            let err = remove_domain_pinned(&pinned, &abs, &boundary).unwrap_err();
            assert!(
                err.to_string().contains("outside control boundary"),
                "got: {err}"
            );
            assert!(abs.is_dir(), "outside-boundary domain must survive");
        }

        #[test]
        fn remove_succeeds_when_unchanged_and_empty() {
            // A real cgroup dir holds only kernfs files (which do not block
            // rmdir); a fake tree must therefore be literally empty for the
            // success path, and `populated` then reads as unavailable->false.
            let dir = tempfile::tempdir().unwrap();
            let abs = dir
                .path()
                .join(cgroup::VIVARIUM_SLICE)
                .join("agent-a.scope");
            fs::create_dir_all(&abs).unwrap();
            let pinned = pinned_domain(&abs).unwrap();
            remove_domain_pinned(&pinned, &abs, &dir.path().join(cgroup::VIVARIUM_SLICE)).unwrap();
            assert!(!abs.exists());
        }

        #[test]
        fn create_domain_at_rolls_back_on_apply_failure() {
            let dir = tempfile::tempdir().unwrap();
            let parent = dir.path().join(cgroup::VIVARIUM_SLICE);
            fs::create_dir(&parent).unwrap();
            // cpu_weight 0 fails cgroup::apply_limits validation.
            let limits = DomainLimits {
                cpu_weight: Some(0),
                ..DomainLimits::default()
            };
            let err = create_domain_at(&parent, "agent-rollback.scope", &limits).unwrap_err();
            assert!(
                err.to_string().contains("invalid cgroup CPU limit"),
                "got: {err}"
            );
            assert!(
                !parent.join("agent-rollback.scope").exists(),
                "partially created domain must be rolled back"
            );
        }

        #[test]
        fn rollback_created_dir_reports_failed_rollback() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("stuck");
            fs::create_dir(&path).unwrap();
            fs::write(path.join("child"), "x").unwrap();
            let err = rollback_created_dir(&path, other("original failure"));
            let text = err.to_string();
            assert!(text.contains("original failure"), "{text}");
            assert!(
                text.contains("rollback"),
                "rollback failure must be reported: {text}"
            );
            assert!(
                path.is_dir(),
                "failed rollback leaves the dir for diagnosis"
            );
            // Successful rollback returns the original error unchanged.
            let empty = dir.path().join("empty");
            fs::create_dir(&empty).unwrap();
            let err = rollback_created_dir(&empty, other("original failure"));
            assert_eq!(err.to_string(), "original failure");
            assert!(!empty.exists());
        }

        #[test]
        fn create_domain_at_uses_pinned_parent() {
            let dir = tempfile::tempdir().unwrap();
            let parent = dir.path().join(cgroup::VIVARIUM_SLICE);
            fs::create_dir(&parent).unwrap();
            let created =
                create_domain_at(&parent, "agent-b.scope", &DomainLimits::default()).unwrap();
            assert!(created.is_dir());
            for name in ["../escape", "..", "", "a/b"] {
                let err = create_domain_at(&parent, name, &DomainLimits::default()).unwrap_err();
                assert!(
                    err.to_string().contains("invalid domain name"),
                    "{name}: {err}"
                );
            }
        }
    }

    #[cfg(feature = "fake-backend")]
    mod fake_contract {
        use super::super::fake::{FakeBackend, PressureField};
        use super::*;
        use crate::backend::adapter::CorePlatformAdapter;
        use vivarium_core::admission::{Admission, AdmissionSample};
        use vivarium_core::config::AdmissionConfig;
        use vivarium_core::runtime_model::{
            check_platform_capabilities, CapabilityStatus, Placement, PlatformCapability,
            PlatformFeature,
        };
        use vivarium_core::Platform;

        #[test]
        fn fake_backend_contract() {
            run_backend_contract(FakeBackend::new);
        }

        #[test]
        fn every_pressure_read_can_be_programmed_unavailable() {
            let domain = DomainId("/fake.slice".to_owned());
            for field in [
                PressureField::Usage,
                PressureField::Limit,
                PressureField::Events,
                PressureField::Psi,
                PressureField::Reclaim,
            ] {
                let fake = FakeBackend::new();
                fake.set_domain_unavailable(&domain, field);
                let sample = fake.resources().pressure_sample(&domain).unwrap();
                match field {
                    PressureField::Usage => {
                        assert_eq!(sample.memory_current_bytes, Metric::Unavailable)
                    }
                    PressureField::Limit => {
                        assert_eq!(sample.effective_limit_bytes, Metric::Unavailable)
                    }
                    PressureField::Events => {
                        assert_eq!(sample.events_high, Metric::Unavailable);
                        assert_eq!(sample.events_max, Metric::Unavailable);
                        assert_eq!(sample.events_oom, Metric::Unavailable);
                        assert_eq!(sample.events_oom_kill, Metric::Unavailable);
                    }
                    PressureField::Psi => assert_eq!(sample.psi_memory, Metric::Unavailable),
                    PressureField::Reclaim => {
                        assert_eq!(
                            fake.resources().reclaim(&domain, 1024).unwrap(),
                            Metric::Unavailable
                        )
                    }
                }
            }
        }

        #[test]
        fn psi_only_unavailable_domain_is_still_decidable() {
            let fake = FakeBackend::new();
            let domain = DomainId("/fake.slice".to_owned());
            fake.set_domain_unavailable(&domain, PressureField::Psi);
            let sample = fake.resources().pressure_sample(&domain).unwrap();
            assert_eq!(sample.psi_memory, Metric::Unavailable);
            assert!(matches!(sample.memory_current_bytes, Metric::Value(_)));
            assert!(matches!(sample.effective_limit_bytes, Metric::Value(_)));

            let adapter = CorePlatformAdapter::from_backend(fake);
            let mut sample = AdmissionSample::from_domains(
                adapter.host_memory().unwrap(),
                adapter.admission_domains(),
            );
            sample.memory_psi = Metric::Unavailable;
            let admission = Admission::new(AdmissionConfig::default());
            let decision = admission.check_memory(&sample, Some(64 * 1024 * 1024));
            assert!(decision.fits(), "PSI-only unavailable must still admit");
        }

        #[test]
        fn usage_unavailable_domain_refuses_admission() {
            let fake = FakeBackend::new();
            let domain = DomainId("/fake.slice".to_owned());
            fake.set_domain_unavailable(&domain, PressureField::Usage);
            let sample = fake.resources().pressure_sample(&domain).unwrap();
            assert_eq!(sample.memory_current_bytes, Metric::Unavailable);

            let adapter = CorePlatformAdapter::from_backend(fake);
            let sample = AdmissionSample::from_domains(
                adapter.host_memory().unwrap(),
                adapter.admission_domains(),
            );
            assert!(sample.domain_metrics_unavailable());
            let admission = Admission::new(AdmissionConfig::default());
            let decision = admission.check_memory(&sample, Some(64 * 1024 * 1024));
            assert!(!decision.fits(), "usage-unavailable domain must refuse");
        }

        #[test]
        fn missing_capability_produces_platform_capability_missing() {
            let fake = FakeBackend::new();
            fake.set_capability(
                PlatformCapability::HardMemoryLimit,
                CapabilityStatus::Unsupported,
            );
            let caps = fake.resources().capabilities().platform;
            let err = check_platform_capabilities(
                &caps,
                Placement::Standalone,
                PlatformFeature::HardLimit,
            )
            .unwrap_err();
            let codes: Vec<String> = err.iter().map(|d| d.code()).collect();
            assert!(
                codes.contains(&"platform_capability_missing:hard_memory_limit".to_owned()),
                "expected capability diagnostic, got {codes:?}"
            );
        }
    }
}
