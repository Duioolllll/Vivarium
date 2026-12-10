use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::thread;

use tempfile::TempDir;
use vivarium_core::admission::{CgroupMemoryLimit, MemoryBound, MemoryControl};
use vivarium_core::gate::{BuildCgroup, GateKey};
use vivarium_core::{PlatformError, PressureControls, Psi, PsiResource};

use super::*;
use crate::rpc;
use crate::store::{Sample, UsageSource};

#[derive(Default)]
struct FakeState {
    owned: bool,
    ownership: BTreeMap<AgentId, OwnershipRecord>,
    exited: bool,
    database: Option<PathBuf>,
    worktrees_created: usize,
    started: usize,
    launch_limits: Vec<Limits>,
    swap: bool,
    cpu_weight: Option<u32>,
    cpu_max: Option<(u64, u64)>,
    memory_events: Option<MemoryEvents>,
    process_group: bool,
    normal_exit: Option<bool>,
    fail_after_launch: bool,
    fail_before_spawn: bool,
    never_started: bool,
    fail_restore: bool,
    restore_index_locked: bool,
    restore_recovery_attempts: usize,
    preserved_restore_paths: Vec<PathBuf>,
    restores: usize,
    verified: usize,
    registered: usize,
    terminated: usize,
    limits: Vec<Limits>,
    snapshots: usize,
    fail_snapshot: bool,
    block_snapshot: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    block_freeze: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    block_before_terminate: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    block_terminate: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    block_verify: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    pressure_full: bool,
    available: Option<u64>,
    cgroup_limit: Option<CgroupMemoryLimit>,
    cgroup_error: bool,
    memory_current: Option<u64>,
    memory_high: Option<u64>,
    memory_errno: Option<i32>,
    memory_writes: usize,
    frozen: bool,
    fail_thaw: bool,
    cpu_critical: bool,
    pressure_ticks: usize,
    block_launch: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    exec_refusal: Option<&'static str>,
    exec_ended: bool,
    supervisor_program: Option<PathBuf>,
    build_populated: Option<bool>,
    // W-4 e2e: actually exec the launch argv (mock-agent binary) and
    // record every argv for assertions.
    exec_argv: bool,
    mock_state_dir: Option<PathBuf>,
    launched_argvs: Vec<Vec<String>>,
}

impl FakeState {
    fn check_owner(&self, expected: &OwnershipRecord) -> Result<(), PlatformError> {
        if self.ownership.get(&expected.agent) != Some(expected) {
            return Err(PlatformError::NotOwned {
                agent: expected.agent.clone(),
                reason: "the requested run no longer owns the agent".into(),
            });
        }
        Ok(())
    }
}

#[derive(Clone, Default)]
pub(super) struct FakePlatform(Arc<Mutex<FakeState>>);

impl Platform for FakePlatform {
    fn capabilities(&self) -> Capabilities {
        let state = self.0.lock().unwrap();
        Capabilities {
            delegated_memory: !state.process_group,
            swap: state.swap,
            cgroup_freeze: true,
            ..Capabilities::default()
        }
    }
    fn cpu_cores(&self) -> usize {
        4
    }
    fn memory_events(&self, _: &OwnershipRecord) -> Option<MemoryEvents> {
        self.0.lock().unwrap().memory_events
    }
    fn exited_normally(&self, _: &OwnershipRecord) -> Option<bool> {
        self.0.lock().unwrap().normal_exit
    }
    fn never_started(&self, _: &OwnershipRecord) -> bool {
        self.0.lock().unwrap().never_started
    }
    fn host_memory(&self) -> Result<HostMemory, PlatformError> {
        Ok(HostMemory {
            total: 8 * 1000 * MB,
            available: self.0.lock().unwrap().available.unwrap_or(7000 * MB),
            swap_total: 0,
            swap_free: 0,
        })
    }
    fn host_psi(&self, resource: PsiResource) -> Result<Metric<Psi>, PlatformError> {
        let mut state = self.0.lock().unwrap();
        if resource == PsiResource::Memory {
            state.pressure_ticks += 1;
        }
        if resource == PsiResource::Memory && state.pressure_full {
            Ok(Metric::Value(Psi {
                full: Some(vivarium_core::PsiLine {
                    avg10: 10.0,
                    ..Default::default()
                }),
                ..Psi::default()
            }))
        } else if resource == PsiResource::Cpu {
            Ok(Metric::Value(Psi {
                some: vivarium_core::PsiLine {
                    avg10: if state.cpu_critical { 100.0 } else { 0.0 },
                    ..Default::default()
                },
                ..Psi::default()
            }))
        } else {
            Ok(Metric::Unavailable)
        }
    }
    fn admission_cgroup_limits(&self) -> Result<Vec<CgroupMemoryLimit>, PlatformError> {
        let state = self.0.lock().unwrap();
        if state.cgroup_error {
            return Err(PlatformError::Io {
                path: "/sys/fs/cgroup/user.slice/memory.current".into(),
                source: std::io::Error::from(std::io::ErrorKind::PermissionDenied),
            });
        }
        Ok(state.cgroup_limit.iter().cloned().collect())
    }
    fn create_agent_scope(&self, _: &AgentId, _: &Limits) -> Result<(), PlatformError> {
        Ok(())
    }
    fn usage(&self, _: &AgentId) -> Result<CgroupUsage, PlatformError> {
        Ok(CgroupUsage {
            memory_current: self.0.lock().unwrap().memory_current.unwrap_or(2140 * MB),
            memory_peak: Metric::Value(2200 * MB),
            swap_current: Metric::Unavailable,
            cpu_usage_usec: Metric::Value(50),
            pids: Metric::Value(2),
            oom_kill: Metric::Unavailable,
            memory_pressure: Metric::Unavailable,
        })
    }
    fn pressure_controls(&self, _: &AgentId) -> Result<PressureControls, PlatformError> {
        let state = self.0.lock().unwrap();
        Ok(PressureControls {
            page_size: 1,
            memory_high: Metric::Value(state.memory_high),
            children_frozen: Metric::Value((state.frozen, state.frozen)),
            cpu_weight: state.cpu_weight.map_or(Metric::Unavailable, Metric::Value),
            cpu_max: state
                .cpu_max
                .map_or(Metric::Unavailable, |limit| Metric::Value(Some(limit))),
            io_weight: Metric::Unavailable,
        })
    }
    fn set_limits(&self, expected: &OwnershipRecord, limits: &Limits) -> Result<(), PlatformError> {
        let mut state = self.0.lock().unwrap();
        state.check_owner(expected)?;
        if limits.memory_high.is_some() {
            state.memory_writes += 1;
            if let Some(errno) = state.memory_errno {
                return Err(PlatformError::Io {
                    path: "/cgroup/memory.high".into(),
                    source: std::io::Error::from_raw_os_error(errno),
                });
            }
            state.memory_high = limits.memory_high;
        }
        state.cpu_weight = limits.cpu_weight.or(state.cpu_weight);
        state.cpu_max = limits.cpu_max.or(state.cpu_max);
        state.limits.push(limits.clone());
        Ok(())
    }
    fn reclaim(&self, expected: &OwnershipRecord, _: u64) -> Result<u64, PlatformError> {
        self.0.lock().unwrap().check_owner(expected)?;
        Ok(0)
    }
    fn freeze_children(
        &self,
        expected: &OwnershipRecord,
        frozen: bool,
    ) -> Result<(), PlatformError> {
        let block = self.0.lock().unwrap().block_freeze.take();
        if let Some((entered, release)) = block {
            entered.send(()).unwrap();
            release.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        let mut state = self.0.lock().unwrap();
        state.check_owner(expected)?;
        if !frozen && state.fail_thaw {
            return Err(PlatformError::Other("fixture could not thaw".into()));
        }
        state.frozen = frozen;
        Ok(())
    }
    fn terminate_if(
        &self,
        expected: &OwnershipRecord,
        _: Duration,
        authorize: Option<&mut dyn FnMut() -> Result<bool, PlatformError>>,
    ) -> Result<Option<usize>, PlatformError> {
        let waiting = self.0.lock().unwrap().block_before_terminate.take();
        if let Some((entered, release)) = waiting {
            entered.send(()).unwrap();
            release.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        {
            let state = self.0.lock().unwrap();
            if authorize.is_some() && state.exited {
                return Ok(Some(0));
            }
            state.check_owner(expected)?;
        }
        if let Some(check) = authorize {
            if !check()? {
                return Ok(None);
            }
        }
        let block = self.0.lock().unwrap().block_terminate.take();
        if let Some((entered, release)) = block {
            entered.send(()).unwrap();
            release.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        let mut state = self.0.lock().unwrap();
        state.check_owner(expected)?;
        assert!(state.owned);
        assert!(state.verified > 0 && state.registered > 0);
        state.terminated += 1;
        state.owned = false;
        state.ownership.remove(&expected.agent);
        state.exited = true;
        state.frozen = false;
        Ok(Some(0))
    }
}

impl Backend for FakePlatform {
    fn platform(&self) -> &dyn Platform {
        self
    }
    fn create_worktree(&self, repo: &Path, _: &AgentId, _: &[String]) -> Result<PathBuf> {
        self.0.lock().unwrap().worktrees_created += 1;
        Ok(repo.to_owned())
    }
    fn verify_worktree(&self, _: &Path, _: &AgentId, _: &Path, _: bool) -> Result<()> {
        Ok(())
    }
    fn launch(
        &self,
        spec: &Launch<'_>,
        persist: impl FnOnce(&OwnershipRecord) -> Result<()>,
    ) -> Result<OwnershipRecord> {
        let mut record = record(&spec.id.0, spec.worktree);
        record.root_start_ticks += self.0.lock().unwrap().started as u64 + 1;
        persist(&record)?;
        let mut state = self.0.lock().unwrap();
        if let Some(path) = &state.database {
            let rows = Store::open(path)?.agents()?;
            let persisted = rows.iter().find(|row| row.id == record.agent).unwrap();
            assert_eq!(persisted.ownership.as_ref(), Some(&record));
            assert_eq!(persisted.state, AgentState::Starting);
        }
        if state.fail_before_spawn {
            state.exited = true;
            bail!("fixture failed before spawning the workload");
        }
        state.owned = true;
        state.exited = false;
        state.ownership.insert(record.agent.clone(), record.clone());
        state.started += 1;
        state.launch_limits.push(spec.limits.clone());
        state.launched_argvs.push(spec.argv.to_vec());
        let exec = state
            .exec_argv
            .then(|| (spec.argv.to_vec(), state.mock_state_dir.clone()));
        let block = state.block_launch.take();
        let fail = state.fail_after_launch;
        drop(state);
        if let Some((argv, mock_state_dir)) = exec {
            let mut command = Command::new(&argv[0]);
            command
                .args(&argv[1..])
                .current_dir(spec.worktree)
                .stdin(std::process::Stdio::null());
            if let Some(dir) = &mock_state_dir {
                command.env("VIVARIUM_MOCK_STATE_DIR", dir);
            }
            match command.output() {
                Ok(output) if output.status.success() => {}
                Ok(output) => bail!(
                    "exec fixture argv {argv:?} exited {}: {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr)
                ),
                Err(err) => bail!("exec fixture argv {argv:?} failed to spawn: {err}"),
            }
        }
        if let Some((started, release)) = block {
            started.send(())?;
            release.recv_timeout(Duration::from_secs(10))?;
        }
        if fail {
            bail!("fixture failed after releasing the workload");
        }
        Ok(record)
    }
    fn verify(&self, _: &OwnershipRecord) -> Result<()> {
        let mut state = self.0.lock().unwrap();
        state.verified += 1;
        let owned = state.owned;
        let block = state.block_verify.take();
        drop(state);
        if let Some((started, release)) = block {
            started.send(())?;
            release.recv_timeout(Duration::from_secs(1))?;
        }
        if !owned {
            bail!("private-session private-pid");
        }
        Ok(())
    }
    fn prepare_build(&self, record: &OwnershipRecord, _: u32) -> Result<Option<BuildCgroup>> {
        self.verify(record)?;
        Ok(self.0.lock().unwrap().build_populated.map(|_| BuildCgroup {
            path: "/fake/builds/build".into(),
            inode: 12,
            parent_inode: 11,
        }))
    }
    fn build_usage(&self, _: &BuildCgroup) -> Result<BuildUsage> {
        let populated = self.0.lock().unwrap().build_populated == Some(true);
        Ok(BuildUsage {
            populated,
            memory_current: Some(if populated { 50 * MB } else { 0 }),
            memory_peak: Some(64 * MB),
            cpu_usage_usec: Some(2000),
        })
    }
    fn remove_build(&self, _: &BuildCgroup) -> Result<bool> {
        Ok(self.0.lock().unwrap().build_populated != Some(true))
    }
    fn register(&self, record: &OwnershipRecord) -> Result<()> {
        let mut state = self.0.lock().unwrap();
        if state.ownership.contains_key(&record.agent) {
            state.check_owner(record)?;
        }
        state.registered += 1;
        state.ownership.insert(record.agent.clone(), record.clone());
        Ok(())
    }
    fn exited(&self, _: &OwnershipRecord) -> Result<bool> {
        Ok(self.0.lock().unwrap().exited)
    }
    fn snapshot(
        &self,
        _: &OwnershipRecord,
        _: &[String],
        registration: &dyn CheckpointRegistration,
    ) -> Result<u64> {
        let mut state = self.0.lock().unwrap();
        assert!(state.owned);
        state.snapshots += 1;
        let (checkpoint, fail, block) = (
            state.snapshots as u64,
            state.fail_snapshot,
            state.block_snapshot.take(),
        );
        drop(state);
        if let Some((started, release)) = block {
            started.send(())?;
            release.recv_timeout(Duration::from_secs(1))?;
        }
        anyhow::ensure!(!fail, "fixture could not create a checkpoint");
        let checkpoint = registration.prepare(checkpoint, "fixture")?;
        registration.complete(checkpoint)?;
        Ok(checkpoint)
    }
    fn reconcile_checkpoints(
        &self,
        _: &Path,
        _: &AgentId,
        _: impl FnOnce(&BTreeMap<u64, String>) -> Result<()>,
    ) -> Result<()> {
        Ok(())
    }
    fn restore(
        &self,
        _: &Path,
        _: &AgentId,
        _: u64,
        _: &[String],
        registration: &dyn CheckpointRegistration,
        mut journal: impl FnMut(RestoreUpdate<'_>) -> Result<()>,
    ) -> Result<RestoreOutcome> {
        let saved = match registration.reserved()? {
            Some((saved, _)) => saved,
            None => registration.prepare(2, "fixture")?,
        };
        registration.complete(saved)?;
        if self.0.lock().unwrap().fail_restore {
            bail!("fixture blocked the restore after its snapshot");
        }
        journal(RestoreUpdate::Prepared(&RestorePlan {
            saved,
            before: "before".into(),
            after: "after".into(),
            after_index: Some("after-index".into()),
            checkout_ready: None,
        }))?;
        let mut state = self.0.lock().unwrap();
        state.restores += 1;
        let result = RestoreOutcome {
            saved,
            preserved: state.preserved_restore_paths.clone(),
        };
        journal(RestoreUpdate::CheckoutReady(&result))?;
        Ok(result)
    }
    fn recover_restore(
        &self,
        path: &Path,
        _: &AgentId,
        _: u64,
        plan: &RestorePlan,
        checkout_ready: impl FnOnce(&RestoreOutcome) -> Result<()>,
    ) -> Result<RestoreOutcome> {
        let mut state = self.0.lock().unwrap();
        state.restore_recovery_attempts += 1;
        if state.restore_index_locked {
            bail!(
                "index lock at {}/index.lock belongs to another Git process",
                path.display()
            );
        }
        // In this fixture the staged index was already installed.
        assert_eq!(state.restores, 1);
        let result = RestoreOutcome {
            saved: plan.saved,
            preserved: plan.checkout_ready.clone().unwrap_or_default(),
        };
        if plan.checkout_ready.is_none() {
            checkout_ready(&result)?;
        }
        Ok(result)
    }
    fn attach(&self, _: &OwnershipRecord, _: &str) -> Command {
        Command::new("true")
    }

    fn exec_refusal(&self, _: u32, _: &str) -> Option<&'static str> {
        self.0.lock().unwrap().exec_refusal
    }

    fn exec_workload_ended(
        &self,
        _: Option<u32>,
        _: Option<u64>,
        _: Option<&str>,
        _: Option<&str>,
    ) -> bool {
        self.0.lock().unwrap().exec_ended
    }

    fn supervisor_program(&self) -> PathBuf {
        self.0
            .lock()
            .unwrap()
            .supervisor_program
            .clone()
            .unwrap_or_else(|| PathBuf::from("vivarium"))
    }
}

/// Backend that implements only the required methods, so the
/// trait defaults under test apply (F-2 fail-closed defaults).
struct MinimalBackend(FakePlatform);

impl Backend for MinimalBackend {
    fn platform(&self) -> &dyn Platform {
        &self.0
    }
    fn create_worktree(&self, repo: &Path, id: &AgentId, copy: &[String]) -> Result<PathBuf> {
        self.0.create_worktree(repo, id, copy)
    }
    fn launch(
        &self,
        spec: &Launch<'_>,
        persist: impl FnOnce(&OwnershipRecord) -> Result<()>,
    ) -> Result<OwnershipRecord> {
        self.0.launch(spec, persist)
    }
    fn verify(&self, record: &OwnershipRecord) -> Result<()> {
        self.0.verify(record)
    }
    fn register(&self, record: &OwnershipRecord) -> Result<()> {
        self.0.register(record)
    }
    fn exited(&self, record: &OwnershipRecord) -> Result<bool> {
        self.0.exited(record)
    }
    fn attach(&self, record: &OwnershipRecord, term: &str) -> Command {
        self.0.attach(record, term)
    }
}

struct NoopRegistration;

impl CheckpointRegistration for NoopRegistration {
    fn prepare(&self, minimum: u64, _: &str) -> Result<u64, PlatformError> {
        Ok(minimum)
    }
    fn complete(&self, _: u64) -> Result<(), PlatformError> {
        Ok(())
    }
}

#[test]
fn backend_defaults_fail_closed_without_linux_work() {
    let backend = MinimalBackend(FakePlatform::default());
    assert_eq!(
        backend.exec_refusal(std::process::id(), "/bin/cat"),
        Some("domain_metrics_unavailable")
    );
    assert!(!backend.exec_workload_ended(None, None, None, None));
    let dir = TempDir::new().unwrap();
    let err = backend
        .verify_worktree(dir.path(), &AgentId("a1".into()), dir.path(), false)
        .err()
        .unwrap();
    assert!(err.to_string().contains("unavailable"), "{err}");
    let record = record("a1", dir.path());
    let err = backend
        .snapshot(&record, &[], &NoopRegistration)
        .err()
        .unwrap();
    assert!(err.to_string().contains("unavailable"), "{err}");
    let err = backend
        .restore(
            dir.path(),
            &AgentId("a1".into()),
            1,
            &[],
            &NoopRegistration,
            |_| Ok(()),
        )
        .err()
        .unwrap();
    assert!(err.to_string().contains("unavailable"), "{err}");
}

#[test]
fn exec_params_hash_matches_known_fnv_vector() {
    // DB-persisted values must not change when the loop moved to
    // vivarium_core::history::fnv1a64 (FNV-1a 64 of the formatted
    // "codex:/repo:4242:268435456" params string).
    assert_eq!(
        exec_params_hash("codex", Path::new("/repo"), 4242, 268_435_456),
        "f74fce3575584ffa"
    );
}

#[test]
fn capacity_reason_flag_tracks_reason_without_reparsing() {
    let dir = TempDir::new().unwrap();
    let mut agent = row(dir.path());
    agent.set_reason(Some("reservation_exceeds_capacity (5 MiB)".into()));
    assert!(agent.capacity_reason);
    agent.set_reason(Some("queue_order".into()));
    assert!(!agent.capacity_reason);
    agent.set_reason(None);
    assert!(!agent.capacity_reason);
}

fn request(
    engine: &mut Engine<FakePlatform>,
    method: &str,
    params: Value,
) -> Result<Reply, RpcError> {
    let (reply, result) = mpsc::channel();
    engine.dispatch(0, method, params, reply);
    engine.await_work();
    result.recv_timeout(Duration::from_secs(2)).unwrap()
}

fn state_reply(engine: &mut Engine<FakePlatform>, method: &str, id: &AgentId) -> AgentState {
    let Reply::Value(value) = request(engine, method, json!({"id": id})).unwrap() else {
        panic!("expected agent state");
    };
    serde_json::from_value(value["state"].clone()).unwrap()
}

pub(super) fn paths(dir: &TempDir) -> Paths {
    Paths {
        socket: dir.path().join("vivarium.sock"),
        state: dir.path().join("db"),
        runtime: dir.path().join("runtime"),
        config: dir.path().join("vivarium.toml"),
    }
}

fn call(engine: &mut Engine<FakePlatform>, client: u64, method: &str, params: Value) -> Value {
    let Reply::Value(value) = call_rpc(engine, client, method, params).unwrap() else {
        panic!("expected a gate response");
    };
    value
}

fn call_rpc(
    engine: &mut Engine<FakePlatform>,
    client: u64,
    method: &str,
    params: Value,
) -> Result<Reply, RpcError> {
    let (reply, result) = mpsc::channel();
    engine.dispatch(client, method, params, reply);
    loop {
        match result.try_recv() {
            Ok(response) => return response,
            Err(mpsc::TryRecvError::Empty) => engine.await_completion(),
            Err(mpsc::TryRecvError::Disconnected) => panic!("response was dropped"),
        }
    }
}

fn record(id: &str, worktree: &Path) -> OwnershipRecord {
    OwnershipRecord {
        agent: AgentId(id.into()),
        owner_token: "secret".into(),
        tmux_socket: "private-socket".into(),
        tmux_session: "private-session".into(),
        root_pid: 90123,
        root_start_ticks: 10,
        cgroup: "/test".into(),
        worktree: worktree.to_owned(),
    }
}

pub(super) fn row(dir: &Path) -> Agent {
    Agent {
        id: AgentId("a3f2".into()),
        provider: "codex".into(),
        request_id: None,
        resume_requests: Default::default(),
        restore_requests: Default::default(),
        repo: dir.to_owned(),
        worktree: Some(dir.to_owned()),
        worktree_setup_required: false,
        ownership: Some(record("a3f2", dir)),
        state: AgentState::Running,
        priority: Priority::Background,
        estimate: 1500 * MB,
        uncapped_estimate: None,
        memory_max: 3000 * MB,
        cpu_weight: None,
        cpu_max: None,
        resource_sources: ResourceSources::default(),
        command: None,
        launch: None,
        outcome: None,
        reason: None,
        capacity_reason: false,
        throttle: Throttle::default(),
        stop_intent: None,
        pending_restart: None,
    }
}

fn tracked_build(dir: &Path, agent: &Agent) -> crate::store::Build {
    let argv = vec!["cargo".to_owned(), "test".to_owned()];
    let signature = CommandSignature::new(dir, &argv);
    crate::store::Build {
        cgroup: BuildCgroup {
            path: dir.join("builds/build"),
            inode: 12,
            parent_inode: 11,
        },
        agent: agent.id.clone(),
        key: GateKey::new(&argv, dir),
        signature: signature_string(&signature).unwrap(),
        estimate: 500 * MB,
        command: None,
        lingering: false,
        fallback_sample: None,
        peak: None,
        cpu: None,
        current: None,
    }
}

fn reserve_build(
    engine: &mut Engine<FakePlatform>,
    dir: &Path,
    agent: &Agent,
) -> crate::store::Build {
    engine.put(agent.clone(), None).unwrap();
    let build = tracked_build(dir, agent);
    engine.store.save_build(&build, None).unwrap();
    engine
        .gate
        .recover(&mut engine.admission, build.key.clone(), build.estimate);
    engine
        .builds
        .insert(build.cgroup.path.clone(), build.clone());
    build
}

fn fail_build_deletes(database: &Path, fail: bool) {
    let connection = rusqlite::Connection::open(database).unwrap();
    if fail {
        connection
            .execute_batch(
                "CREATE TRIGGER fail_build_delete BEFORE DELETE ON builds
                 BEGIN SELECT RAISE(FAIL, 'injected database failure'); END;",
            )
            .unwrap();
    } else {
        connection
            .execute_batch("DROP TRIGGER fail_build_delete")
            .unwrap();
    }
}

impl Engine<FakePlatform> {
    fn run(&mut self, run: Run, repo: PathBuf, config: Config) -> Result<AgentView> {
        let binary = work::run_binary(&run, &repo, &config);
        self.run_prepared(run, repo, config, binary.as_ref())
    }

    fn enqueue(&mut self, agent: &Agent) -> Result<()> {
        let sample = self.admission_memory();
        self.submit_admission(
            agent.clone(),
            job(agent, self.caps.delegated_memory),
            sample,
        )
    }
}

#[test]
fn sqlite_persists_ownership_events_samples_and_snapshots() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("test.db");
    let agent = row(dir.path());
    let example = r#"{"ts":"2026-12-07T10:52:03+09:00","agent":"a3f2","type":"state","from":"Running","to":"Evicted","reason":"memory_psi_full","mem_mb":2140,"snapshot":"cp-1"}"#;
    let event: Event = serde_json::from_str(example).unwrap();
    {
        let mut store = Store::open(&path).unwrap();
        store.save(&agent, Some(&event)).unwrap();
        store.snapshot(&agent.id, 1, &event.ts).unwrap();
        store
            .sample(
                "cargo test",
                &Sample {
                    peak_bytes: 2200 * MB,
                    cpu_usec: 42,
                    memory_source: UsageSource::Cgroup,
                    cpu_source: UsageSource::Wait4,
                },
            )
            .unwrap();
    }
    let store = Store::open(&path).unwrap();
    let agents = store.agents().unwrap();
    assert_eq!(agents[0].ownership, agent.ownership);
    assert_eq!(agents[0].priority, Priority::Background);
    assert_eq!(agents[0].estimate, 1500 * MB);
    let events = store.events(0).unwrap();
    assert_eq!(serde_json::to_string(&events[0].1).unwrap(), example);
    assert!(store.events(events[0].0).unwrap().is_empty());
    assert!(store.has_snapshot(&agent.id, 1).unwrap());
    let samples = store.samples("cargo test").unwrap();
    assert_eq!(samples[0].peak_bytes, 2200 * MB);
    assert_eq!(samples[0].cpu_usec, 42);
    assert_eq!(samples[0].memory_source, UsageSource::Cgroup);
    assert_eq!(samples[0].cpu_source, UsageSource::Wait4);
}

#[test]
fn restart_reverifies_before_terminating_and_hides_ownership() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    let agent = row(dir.path());
    let backend = FakePlatform::default();
    {
        let mut engine = Engine::new(backend.clone(), paths.clone()).unwrap();
        engine.put(agent.clone(), None).unwrap();
    }
    {
        let mut engine = Engine::new(backend.clone(), paths.clone()).unwrap();
        engine.await_work();
        assert_eq!(engine.get(&agent.id).unwrap().state, AgentState::Error);
        let err = request(&mut engine, "stop", json!({"id":agent.id})).unwrap_err();
        assert!(!err.message.contains("private"));
        let state = backend.0.lock().unwrap();
        assert_eq!(state.registered, 0);
        assert_eq!(state.terminated, 0);
    }
    backend.0.lock().unwrap().owned = true;
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    engine.await_work();
    assert_eq!(backend.0.lock().unwrap().registered, 1);
    assert_eq!(engine.get(&agent.id).unwrap().state, AgentState::Done);
    let Reply::Value(agents) = engine.handle(0, "ls", json!({})).unwrap() else {
        panic!()
    };
    let agents = agents.to_string();
    assert!(!agents.contains("private"));
    assert!(!agents.contains("90123"));
    assert_eq!(
        state_reply(&mut engine, "stop", &agent.id),
        AgentState::Done
    );
    assert_eq!(backend.0.lock().unwrap().terminated, 1);
}

#[test]
fn restart_ends_a_never_started_recovered_agent() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    let mut agent = row(dir.path());
    agent.state = AgentState::Starting;
    agent.reason = Some("launch_prepared".into());
    let backend = FakePlatform::default();
    {
        let mut engine = Engine::new(backend.clone(), paths.clone()).unwrap();
        engine.put(agent.clone(), None).unwrap();
    }
    {
        let mut state = backend.0.lock().unwrap();
        state.owned = true;
        state.never_started = true;
    }
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    engine.await_work();
    let recovered = engine.get(&agent.id).unwrap();
    assert_eq!(recovered.state, AgentState::Error);
    assert_eq!(recovered.reason.as_deref(), Some("launch_never_started"));
    assert_eq!(recovered.ownership, None);
    assert_eq!(backend.0.lock().unwrap().terminated, 1);
    assert!(!engine
        .admission
        .update_usage(&agent.id, Metric::Unavailable));
}

#[test]
fn restart_finishes_a_verified_interrupted_eviction() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    let mut agent = row(dir.path());
    agent.stop_intent = Some(StopIntent {
        state: AgentState::Evicted,
        reason: "memory_pressure".into(),
        checkpoint: Some(1),
        started: false,
    });
    let backend = FakePlatform::default();
    let mut engine = Engine::new(backend.clone(), paths.clone()).unwrap();
    engine.put(agent.clone(), None).unwrap();
    drop(engine);
    backend.0.lock().unwrap().owned = true;
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    engine.await_work();
    assert_eq!(backend.0.lock().unwrap().terminated, 1);
    assert_eq!(engine.get(&agent.id).unwrap().state, AgentState::Evicted);
    assert_eq!(engine.admission.queue_position(&agent.id), Some(1));
    assert_eq!(
        engine.store.events(0).unwrap()[0].1.snapshot.as_deref(),
        Some("cp-1")
    );
}

#[test]
fn build_cleanup_retains_reservation_after_database_failure_and_recovers() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    let agent = row(dir.path());
    let platform = FakePlatform::default();
    {
        let mut state = platform.0.lock().unwrap();
        state.owned = true;
        state.build_populated = Some(false);
    }
    let mut engine = Engine::new(platform, paths.clone()).unwrap();
    let build = reserve_build(&mut engine, dir.path(), &agent);
    let database = paths.state.join("vivarium.sqlite3");
    fail_build_deletes(&database, true);

    engine.update_gate_tracking();
    engine.await_work();

    let retry = &engine.build_cleanup_retries[&build.cgroup.path];
    assert_eq!(retry.attempts, 1);
    assert!(!retry.failed);
    assert!(engine.builds.contains_key(&build.cgroup.path));
    assert_eq!(engine.store.builds().unwrap().len(), 1);

    for _ in 0..3 {
        engine.update_gate_tracking();
    }
    assert_eq!(
        engine.build_cleanup_retries[&build.cgroup.path].attempts, 1,
        "cleanup must not retry before its backoff expires"
    );

    fail_build_deletes(&database, false);
    let retry_at = engine.build_cleanup_retries[&build.cgroup.path].retry_at;
    engine.start = Instant::now() - retry_at - Duration::from_secs(1);
    engine.update_gate_tracking();
    engine.await_work();

    assert!(!engine.builds.contains_key(&build.cgroup.path));
    assert!(engine.store.builds().unwrap().is_empty());
}

#[test]
fn persistent_build_cleanup_failure_is_reported_retained_and_eventually_recovered() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    let agent = row(dir.path());
    let platform = FakePlatform::default();
    {
        let mut state = platform.0.lock().unwrap();
        state.owned = true;
        state.build_populated = Some(false);
    }
    let mut engine = Engine::new(platform, paths.clone()).unwrap();
    let build = reserve_build(&mut engine, dir.path(), &agent);
    let database = paths.state.join("vivarium.sqlite3");
    fail_build_deletes(&database, true);

    for _ in 0..super::work::BUILD_CLEANUP_RETRY_LIMIT {
        engine.update_gate_tracking();
        engine.await_work();
        if engine.build_cleanup_retries[&build.cgroup.path].attempts
            < super::work::BUILD_CLEANUP_RETRY_LIMIT
        {
            let retry_at = engine.build_cleanup_retries[&build.cgroup.path].retry_at;
            engine.start = Instant::now() - retry_at - Duration::from_secs(1);
        }
    }

    let retry = &engine.build_cleanup_retries[&build.cgroup.path];
    assert_eq!(retry.attempts, super::work::BUILD_CLEANUP_RETRY_LIMIT);
    assert!(retry.failed);
    assert!(engine.builds.contains_key(&build.cgroup.path));
    assert_eq!(engine.store.builds().unwrap().len(), 1);

    fail_build_deletes(&database, false);
    let retry_at = engine.build_cleanup_retries[&build.cgroup.path].retry_at;
    engine.start = Instant::now() - retry_at - Duration::from_secs(1);
    engine.update_gate_tracking();
    engine.await_work();

    assert!(!engine.builds.contains_key(&build.cgroup.path));
    assert!(engine.store.builds().unwrap().is_empty());
}

#[test]
fn daemon_restart_recovers_a_build_with_incomplete_cleanup() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    let agent = row(dir.path());
    let platform = FakePlatform::default();
    {
        let mut state = platform.0.lock().unwrap();
        state.owned = true;
        state.build_populated = Some(false);
    }
    let build = {
        let mut engine = Engine::new(platform.clone(), paths.clone()).unwrap();
        reserve_build(&mut engine, dir.path(), &agent)
    };

    let database = paths.state.join("vivarium.sqlite3");
    fail_build_deletes(&database, true);
    let mut engine = Engine::new(platform.clone(), paths.clone()).unwrap();
    engine.await_work();
    assert!(engine.builds.contains_key(&build.cgroup.path));
    assert_eq!(engine.store.builds().unwrap().len(), 1);
    drop(engine);

    fail_build_deletes(&database, false);
    let mut engine = Engine::new(platform, paths).unwrap();
    engine.await_work();

    assert!(!engine.builds.contains_key(&build.cgroup.path));
    assert!(engine.store.builds().unwrap().is_empty());
}

#[test]
fn gate_timeout_preserves_order_and_never_grants_without_memory() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[gate.build]\nmax_wait_s=0\n").unwrap();
    let platform = FakePlatform::default();
    platform.0.lock().unwrap().available = Some(0);
    let mut engine = Engine::new(platform.clone(), paths).unwrap();
    let acquire = |engine: &mut Engine<FakePlatform>, client, argv: &[&str]| {
        let Reply::Value(reply) = call_rpc(
            engine,
            client,
            "gate.acquire",
            json!({
                "class":"build","argv":argv,"cwd":dir.path()
            }),
        )
        .unwrap() else {
            panic!()
        };
        reply
    };
    let timeout = |position| {
        json!({
            "status":"timed_out","position":position,
            "stderr":format!("vivarium: timed out waiting for memory. Run the same command again to keep your place in line (currently #{position}).")
        })
    };
    assert_eq!(acquire(&mut engine, 1, &["cargo", "test"]), timeout(1));
    assert_eq!(acquire(&mut engine, 2, &["cargo", "build"]), timeout(2));
    engine.disconnect(1);
    assert_eq!(acquire(&mut engine, 3, &["cargo", "test"]), timeout(1));
    platform.0.lock().unwrap().available = None;
    assert_eq!(
        acquire(&mut engine, 3, &["cargo", "test"]),
        json!({"status":"granted"})
    );
    assert!(call_rpc(
        &mut engine,
        2,
        "gate.acquire",
        json!({"class":"build","argv":["cargo","test"],"cwd":dir.path()})
    )
    .is_err());
    engine.disconnect(3);
    assert_eq!(
        acquire(&mut engine, 4, &["cargo", "test"]),
        json!({"status":"granted"})
    );
}

#[test]
fn delegated_gate_returns_token_and_recovers_lingering_memory() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[gate.build]\ntokens=1\n").unwrap();
    let backend = FakePlatform::default();
    {
        let mut state = backend.0.lock().unwrap();
        state.owned = true;
        state.build_populated = Some(true);
    }
    let mut engine = Engine::new(backend.clone(), paths.clone()).unwrap();
    let agent = row(dir.path());
    engine.put(agent.clone(), None).unwrap();
    let first = json!({
        "class":"build","argv":["cargo","test"],"cwd":dir.path(),
        "agent":agent.id,"launcher":123
    });
    let second = json!({"class":"build","argv":["/bin/true"],"cwd":dir.path()});
    let fallback = json!({
        "build":"/fake/builds/build",
        "sample":{"peak_bytes":12,"cpu_usec":3,"memory_source":"wait4","cpu_source":"wait4"}
    });
    assert_eq!(
        call(&mut engine, 1, "gate.acquire", first)["status"],
        "preparing"
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        engine.drain_work(engine.start.elapsed());
        let polled = call(&mut engine, 1, "gate.poll", json!({}));
        if polled["status"] == "granted" {
            assert_eq!(polled["build"]["inode"], 12);
            break;
        }
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    engine.sample_builds();
    assert_eq!(engine.controlled_build_memory(&agent.id), 50 * MB);
    drop(engine);

    let mut engine = Engine::new(backend.clone(), paths.clone()).unwrap();
    assert_eq!(
        call(&mut engine, 2, "gate.acquire", second.clone())["status"],
        "waiting"
    );
    call(&mut engine, 1, "gate.finish", fallback);
    assert_eq!(engine.lingering_builds(&agent.id), (1, Some(50)));
    assert_eq!(
        call(&mut engine, 2, "gate.poll", json!({}))["status"],
        "granted"
    );
    engine.disconnect(2);
    drop(engine);

    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    assert_eq!(engine.lingering_builds(&agent.id), (1, Some(50)));
    assert_eq!(
        call(&mut engine, 3, "gate.acquire", second)["status"],
        "granted"
    );
    engine.disconnect(3);
    backend.0.lock().unwrap().build_populated = Some(false);
    engine.update_gate_tracking();
    engine.await_work();
    assert_eq!(engine.lingering_builds(&agent.id).0, 0);
    let events = engine.store.events(0).unwrap();
    assert!(events
        .iter()
        .any(|(_, event)| event.kind == "build_lingering"));
    let signature = CommandSignature::new(dir.path(), &["cargo".into(), "test".into()]);
    let samples = engine
        .store
        .samples(&signature_string(&signature).unwrap())
        .unwrap();
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0].peak_bytes, 64 * MB);
    assert_eq!(samples[0].cpu_usec, 2000);
    assert_eq!(samples[0].memory_source, UsageSource::Cgroup);
    assert_eq!(samples[0].cpu_source, UsageSource::Cgroup);
}

#[test]
fn docker_gate_persists_discovery_before_grant_and_hands_off_to_admission() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    let mut engine = Engine::new(FakePlatform::default(), paths).unwrap();
    let argv = ["docker", "run", "-d", "fixture"].map(str::to_string);
    let crate::docker::DiscoveryResult::Ready(discovery) =
        crate::docker::Discovery::from_command(Path::new("docker"), &argv, dir.path())
    else {
        panic!("expected Docker run discovery");
    };
    let granted = call(
        &mut engine,
        1,
        "gate.acquire",
        json!({
            "class":"build","argv":argv,"cwd":dir.path(),"docker":discovery
        }),
    );
    let rows = engine.store.docker_reservations().unwrap();
    let key = rows.keys().next().unwrap();
    assert_eq!(granted["docker_label"]["index"], 2);
    assert_eq!(
        granted["docker_label"]["labels"][0],
        format!("vivarium.gate={key}")
    );
    let host = FakePlatform::default().host_memory().unwrap();
    let reservations = |admission: &mut Admission| {
        let id = AgentId("probe".into());
        let decision = admission
            .submit(
                Job {
                    id: id.clone(),
                    priority: Priority::Background,
                    expected_peak_bytes: Some(1),
                },
                host,
            )
            .unwrap();
        admission.cancel(&id);
        admission.finish(&id);
        decision.memory.external
    };
    assert_eq!(reservations(&mut engine.admission)[key], 2048 * MB);
    call(&mut engine, 1, "gate.finish", json!({}));
    assert_eq!(reservations(&mut engine.admission)[key], 2048 * MB);
}

#[test]
fn rpc_round_trips_notification_batch_and_jsonl_stream() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    let mut engine = Engine::new(FakePlatform::default(), paths).unwrap();
    let agent = row(dir.path());
    let event = Event {
        ts: "2026-12-07T10:52:03+09:00".into(),
        agent: Some(agent.id.clone()),
        kind: "state".into(),
        from: Some(AgentState::Running),
        to: Some(AgentState::Evicted),
        reason: Some("memory_psi_full".into()),
        mem_mb: Some(2140),
        snapshot: Some("cp-1".into()),
        count: None,
        errno: None,
        admission_memory: None,
        admission_total: None,
        admission_fallback_reason: None,
        diagnostic: None,
    };
    engine.put(agent, Some(event.clone())).unwrap();
    let (mut client, server) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let (scheduler, messages) = rpc::scheduler_channel(4);
    let serving = thread::spawn(move || rpc::connection(server, 7, scheduler).unwrap());
    let worker = thread::spawn(move || {
        for message in messages.iter() {
            match message {
                Message::Request {
                    client,
                    method,
                    params,
                    reply,
                    ..
                } => {
                    reply.send(engine.handle(client, &method, params)).unwrap();
                }
                Message::Events { after, reply } => reply.send(engine.store.events(after)).unwrap(),
                Message::Disconnect(client) => engine.disconnect(client),
            }
        }
    });
    let mut reader = BufReader::new(client.try_clone().unwrap());
    let mut response = || {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()
    };
    writeln!(client, "{{!").unwrap();
    assert_eq!(response()["error"]["code"], -32700);
    writeln!(client, r#"[{{"jsonrpc":"2.0","method":"top"}},{{"jsonrpc":"2.0","method":"absent","id":"m"}},{{"jsonrpc":"2.0","method":"ls","id":9}}]"#).unwrap();
    let batch = response();
    assert_eq!(batch.as_array().unwrap().len(), 2);
    assert_eq!(batch[0]["id"], "m");
    assert_eq!(batch[0]["error"]["code"], -32601);
    assert_eq!(batch[1]["result"][0]["id"], "a3f2");

    writeln!(
        client,
        r#"{{"jsonrpc":"2.0","method":"events.follow","params":{{}},"id":11}}"#
    )
    .unwrap();
    assert_eq!(
        response(),
        json!({"jsonrpc":"2.0","id":11,"result":{"following":true}})
    );
    assert_eq!(response(), serde_json::to_value(event).unwrap());
    drop(reader);
    drop(client);
    serving.join().unwrap();
    worker.join().unwrap();
}

#[test]
fn memory_pressure_snapshots_evicts_and_restores_through_rpc() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    let agent = row(dir.path());
    let backend = FakePlatform::default();
    backend.0.lock().unwrap().owned = true;
    backend.0.lock().unwrap().pressure_full = true;
    let mut engine = Engine::new(backend.clone(), paths.clone()).unwrap();
    engine.put(agent.clone(), None).unwrap();
    drop(engine);
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    engine.await_work();
    for tick in [0, 2, 4] {
        engine.start = Instant::now() - Duration::from_secs(tick);
        engine.tick().unwrap();
        engine.await_work();
    }
    assert_eq!(engine.get(&agent.id).unwrap().state, AgentState::Evicted);
    assert_eq!(engine.admission.queue_position(&agent.id), Some(1));
    assert!(engine.store.has_snapshot(&agent.id, 1).unwrap());
    {
        let seen = backend.0.lock().unwrap();
        assert_eq!(seen.snapshots, 1);
        assert_eq!(seen.terminated, 1);
        assert!(seen
            .limits
            .iter()
            .any(|limits| limits.memory_high.is_some()));
    }
    assert!(request(&mut engine, "restore", json!({"id":agent.id})).is_err());
    assert!(request(&mut engine, "restore", json!({"id":agent.id,"cp":3})).is_err());
    request(&mut engine, "restore", json!({"id":agent.id,"cp":1})).unwrap();
    assert!(engine.store.has_snapshot(&agent.id, 2).unwrap());
    request(&mut engine, "stop", json!({"id":agent.id})).unwrap();
    assert!(engine.admission.queue_position(&agent.id).is_none());
}

pub(super) fn eviction_fixture(
    dir: &TempDir,
    allow_uncheckpointed: bool,
) -> (Engine<FakePlatform>, FakePlatform, AgentId) {
    let paths = paths(dir);
    paths.prepare().unwrap();
    std::fs::write(
        &paths.config,
        format!(
            "allow_eviction_without_checkpoint={allow_uncheckpointed}\n[gate.build]\nmatch=[]\n"
        ),
    )
    .unwrap();
    let backend = FakePlatform::default();
    backend.0.lock().unwrap().owned = true;
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    let agent = row(dir.path());
    engine
        .admission
        .recover(job(&agent, true), Metric::Unavailable)
        .unwrap();
    engine.put(agent.clone(), None).unwrap();
    (engine, backend, agent.id)
}

fn block_snapshot(backend: &FakePlatform) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (started, entered) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    backend.0.lock().unwrap().block_snapshot = Some((started, blocked));
    (entered, release)
}

#[test]
fn stop_preempts_a_blocked_eviction_and_registers_its_late_checkpoint() {
    let dir = TempDir::new().unwrap();
    let (mut engine, backend, id) = eviction_fixture(&dir, false);
    let (entered, release) = block_snapshot(&backend);
    engine.start_eviction(&id).unwrap();
    entered.recv_timeout(Duration::from_secs(1)).unwrap();
    let (reply, stopped) = mpsc::channel();
    engine.dispatch(1, "stop", json!({"id": id}), reply);
    let requested_at = engine.start.elapsed();
    engine.drain_work(work::STOP_PREEMPT - Duration::from_millis(1));
    assert!(stopped.try_recv().is_err());
    engine.drain_work(requested_at + work::STOP_PREEMPT);
    while engine.flights.contains_key(&id) {
        engine.await_completion();
    }
    assert!(matches!(stopped.try_recv(), Ok(Ok(Reply::Value(value))) if value["state"] == "Done"));
    assert_eq!(backend.0.lock().unwrap().terminated, 1);
    assert!(engine.detached_evictions.contains_key(&id));
    release.send(()).unwrap();
    engine.await_work();
    assert_eq!(engine.get(&id).unwrap().state, AgentState::Done);
    assert!(engine.store.has_snapshot(&id, 1).unwrap());
    assert!(!engine.detached_evictions.contains_key(&id));
}

#[test]
fn stop_accepts_eviction_completion_before_its_preemption_deadline() {
    let dir = TempDir::new().unwrap();
    let (mut engine, backend, id) = eviction_fixture(&dir, false);
    let (entered, release) = block_snapshot(&backend);
    engine.start_eviction(&id).unwrap();
    entered.recv_timeout(Duration::from_secs(1)).unwrap();
    let (reply, stopped) = mpsc::channel();
    engine.dispatch(1, "stop", json!({"id": id}), reply);

    release.send(()).unwrap();
    engine.await_work();

    assert!(matches!(stopped.try_recv(), Ok(Ok(Reply::Value(value))) if value["state"] == "Done"));
    assert_eq!(backend.0.lock().unwrap().terminated, 1);
    assert!(!engine.flights.contains_key(&id));
    assert!(!engine.detached_evictions.contains_key(&id));
}

#[test]
fn stale_eviction_freeze_cannot_touch_a_resumed_run() {
    let dir = TempDir::new().unwrap();
    let (mut engine, backend, id) = eviction_fixture(&dir, false);
    let old = engine.get(&id).unwrap().ownership.unwrap();
    let (entered, paused) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    backend.0.lock().unwrap().block_freeze = Some((entered, wait));
    engine.start_eviction(&id).unwrap();
    paused.recv_timeout(Duration::from_secs(1)).unwrap();

    let (reply, stopped) = mpsc::channel();
    engine.dispatch(1, "stop", json!({"id": id}), reply);
    engine.drain_work(engine.start.elapsed() + work::STOP_PREEMPT);
    while engine.flights.contains_key(&id) {
        engine.await_completion();
    }
    assert!(matches!(stopped.try_recv(), Ok(Ok(Reply::Value(value))) if value["state"] == "Done"));
    let (reply, resumed) = mpsc::channel();
    engine.dispatch(1, "resume", json!({"id":id}), reply);
    while engine.flights.contains_key(&id) {
        engine.await_completion();
    }
    assert!(
        matches!(resumed.try_recv(), Ok(Ok(Reply::Value(value))) if value["state"] == "Running")
    );
    let new = engine.get(&id).unwrap().ownership.unwrap();
    assert_ne!(old, new);
    release.send(()).unwrap();
    engine.await_work();

    assert!(!backend.0.lock().unwrap().frozen);
    assert!(backend.freeze_children(&old, true).is_err());
    assert!(backend.set_limits(&old, &Limits::default()).is_err());
    assert!(backend.reclaim(&old, 1).is_err());
    assert!(backend.terminate(&old, Duration::ZERO).is_err());
    assert_eq!(engine.get(&id).unwrap().ownership, Some(new));
}

#[test]
fn stop_upgrades_an_eviction_already_terminating() {
    let dir = TempDir::new().unwrap();
    let (mut engine, backend, id) = eviction_fixture(&dir, false);
    let (entered, terminating) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    backend.0.lock().unwrap().block_terminate = Some((entered, wait));
    engine.start_eviction(&id).unwrap();
    engine.await_completion();
    terminating.recv_timeout(Duration::from_secs(1)).unwrap();
    assert_eq!(
        engine.store.agent(&id).unwrap().stop_intent.unwrap().state,
        AgentState::Evicted
    );

    let (reply, stopped) = mpsc::channel();
    engine.dispatch(1, "stop", json!({"id": id}), reply);
    let saved = engine.store.agent(&id).unwrap().stop_intent.unwrap();
    assert_eq!((saved.state, saved.checkpoint), (AgentState::Done, Some(1)));
    release.send(()).unwrap();
    engine.await_work();
    assert!(matches!(stopped.try_recv(), Ok(Ok(Reply::Value(value))) if value["state"] == "Done"));
    assert!(engine.admission.queue_position(&id).is_none());
    engine.tick_at(Duration::from_secs(1)).unwrap();
    engine.await_work();
    assert_eq!(backend.0.lock().unwrap().started, 0);
}

#[test]
fn restart_rechecks_policy_for_all_live_emergency_stops() {
    for (started, pressure_full, allow, exited) in [
        (false, false, true, false),
        (true, false, true, false),
        (true, true, false, false),
        (true, true, true, false),
        (false, false, false, true),
        (true, false, false, true),
    ] {
        let dir = TempDir::new().unwrap();
        let (mut engine, backend, id) = eviction_fixture(&dir, allow);
        let mut agent = engine.get(&id).unwrap();
        agent.stop_intent = Some(StopIntent {
            state: AgentState::Evicted,
            reason: "memory_emergency_no_checkpoint".into(),
            checkpoint: None,
            started,
        });
        engine.put(agent, None).unwrap();
        drop(engine);
        {
            let mut state = backend.0.lock().unwrap();
            state.pressure_full = pressure_full;
            state.owned = !exited;
            state.exited = exited;
        }

        let mut engine = Engine::new(backend.clone(), paths(&dir)).unwrap();
        engine.await_work();
        let agent = engine.get(&id).unwrap();
        assert!(agent.stop_intent.is_none());
        let terminated = pressure_full && allow && !exited;
        assert_eq!(
            backend.0.lock().unwrap().terminated,
            usize::from(terminated)
        );
        if exited || terminated {
            assert_eq!(agent.state, AgentState::Evicted);
        } else {
            assert_eq!(agent.state, AgentState::Running);
            assert_eq!(
                agent.reason.as_deref(),
                Some("emergency_eviction_cancelled")
            );
        }
    }
}

#[test]
fn emergency_rechecks_pressure_after_waiting_to_terminate() {
    let dir = TempDir::new().unwrap();
    let (mut engine, backend, id) = eviction_fixture(&dir, true);
    let (entered, waiting) = mpsc::channel();
    let (release, acquire) = mpsc::channel();
    {
        let mut state = backend.0.lock().unwrap();
        state.pressure_full = true;
        state.block_before_terminate = Some((entered, acquire));
    }
    let mut agent = engine.get(&id).unwrap();
    agent.stop_intent = Some(StopIntent {
        state: AgentState::Evicted,
        reason: "memory_emergency_no_checkpoint".into(),
        checkpoint: None,
        started: true,
    });
    engine.put(agent.clone(), None).unwrap();
    engine.queue_stop(agent, &mut Vec::new()).unwrap();
    waiting.recv_timeout(Duration::from_secs(2)).unwrap();
    backend.0.lock().unwrap().pressure_full = false;
    release.send(()).unwrap();
    engine.await_work();
    assert_eq!(engine.get(&id).unwrap().state, AgentState::Running);
    assert_eq!(backend.0.lock().unwrap().terminated, 0);
}

#[test]
fn emergency_stop_marks_started_before_terminating() {
    let dir = TempDir::new().unwrap();
    let (mut engine, backend, id) = eviction_fixture(&dir, true);
    let (entered, terminating) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    {
        let mut state = backend.0.lock().unwrap();
        state.pressure_full = true;
        state.block_terminate = Some((entered, wait));
    }
    let mut agent = engine.get(&id).unwrap();
    agent.stop_intent = Some(StopIntent {
        state: AgentState::Evicted,
        reason: "memory_emergency_no_checkpoint".into(),
        checkpoint: None,
        started: false,
    });
    engine.put(agent.clone(), None).unwrap();
    engine.queue_stop(agent, &mut Vec::new()).unwrap();
    terminating.recv_timeout(Duration::from_secs(1)).unwrap();
    assert!(
        engine
            .store
            .agent(&id)
            .unwrap()
            .stop_intent
            .unwrap()
            .started
    );
    backend.0.lock().unwrap().pressure_full = false;
    release.send(()).unwrap();
    engine.await_work();
    assert_eq!(engine.get(&id).unwrap().state, AgentState::Evicted);
}

#[test]
fn eviction_checkpoint_failure_freezes_and_retries_by_default() {
    let dir = TempDir::new().unwrap();
    let (mut engine, backend, id) = eviction_fixture(&dir, false);
    {
        let mut state = backend.0.lock().unwrap();
        state.pressure_full = true;
        state.fail_snapshot = true;
    }
    engine.start_monitor(engine.get(&id).unwrap()).unwrap();
    engine.await_work();
    for tick in [0, 2, 4] {
        engine.start = Instant::now() - Duration::from_secs(tick);
        engine.tick().unwrap();
        engine.await_work();
    }
    let agent = engine.get(&id).unwrap();
    assert_eq!(agent.state, AgentState::Throttled);
    assert_eq!(agent.reason.as_deref(), Some("eviction_checkpoint_failed"));
    assert!(agent.stop_intent.is_none());
    assert!(engine.admission.is_blocked());
    {
        let mut state = backend.0.lock().unwrap();
        assert!(state.frozen);
        assert_eq!(state.terminated, 0);
        assert_eq!(state.snapshots, 1);
        state.fail_snapshot = false;
    }
    engine.start = Instant::now() - Duration::from_secs(8);
    engine.tick().unwrap();
    engine.await_work();
    assert_eq!(engine.get(&id).unwrap().state, AgentState::Evicted);
    assert!(engine.store.has_snapshot(&id, 2).unwrap());
}

#[test]
fn eviction_snapshot_deadline_requires_critical_pressure_and_opt_in() {
    for (critical, allow) in [(true, false), (false, true), (true, true)] {
        let dir = TempDir::new().unwrap();
        let (mut engine, backend, id) = eviction_fixture(&dir, allow);
        backend.0.lock().unwrap().pressure_full = critical;
        engine.tick().unwrap();
        engine.await_work();
        let (entered, release) = block_snapshot(&backend);
        engine.start_eviction(&id).unwrap();
        let submitted_at = engine.start.elapsed();
        entered.recv_timeout(Duration::from_secs(1)).unwrap();
        engine.drain_work(work::EVICT_SNAPSHOT_DEADLINE - Duration::from_millis(1));
        assert!(!engine.detached_evictions.contains_key(&id));
        engine.drain_work(submitted_at + work::EVICT_SNAPSHOT_DEADLINE);
        while engine.flights.contains_key(&id) {
            engine.await_completion();
        }
        let agent = engine.get(&id).unwrap();
        if critical && allow {
            assert_eq!(agent.state, AgentState::Evicted);
            assert_eq!(
                agent.reason.as_deref(),
                Some("memory_emergency_no_checkpoint")
            );
            let events = engine.store.events(0).unwrap();
            assert!(events.iter().any(|(_, event)| {
                event.reason.as_deref() == Some("memory_emergency_no_checkpoint")
                    && event.snapshot.is_none()
            }));
        } else {
            assert!(agent.ownership.is_some());
            assert!(agent.stop_intent.is_none());
            assert_eq!(agent.state, AgentState::Throttled);
            assert_eq!(agent.reason.as_deref(), Some("eviction_checkpoint_failed"));
            assert!(backend.0.lock().unwrap().frozen);
        }
        release.send(()).unwrap();
        engine.await_work();
        assert!(engine.store.has_snapshot(&id, 1).unwrap());
    }
}

#[test]
fn opted_in_critical_eviction_can_stop_after_a_snapshot_error() {
    let dir = TempDir::new().unwrap();
    let (mut engine, backend, id) = eviction_fixture(&dir, true);
    {
        let mut state = backend.0.lock().unwrap();
        state.pressure_full = true;
        state.fail_snapshot = true;
    }
    engine.tick().unwrap();
    engine.await_work();
    engine.start_eviction(&id).unwrap();
    engine.await_work();
    let agent = engine.get(&id).unwrap();
    assert_eq!(agent.state, AgentState::Evicted);
    assert_eq!(
        agent.reason.as_deref(),
        Some("memory_emergency_no_checkpoint")
    );
    assert_eq!(backend.0.lock().unwrap().terminated, 1);
    assert!(!engine.store.has_snapshot(&id, 1).unwrap());
}

#[test]
fn doctor_responds_while_an_attach_ownership_check_is_blocked() {
    let dir = TempDir::new().unwrap();
    let (mut engine, backend, id) = eviction_fixture(&dir, false);
    let (started, entered) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    backend.0.lock().unwrap().block_verify = Some((started, blocked));
    let (reply, attach) = mpsc::channel();
    engine.dispatch(
        1,
        "attach",
        json!({"id":id,"tty":"/dev/pts/1","term":"xterm"}),
        reply,
    );
    entered.recv_timeout(Duration::from_secs(1)).unwrap();
    assert!(matches!(attach.try_recv(), Err(mpsc::TryRecvError::Empty)));
    let doctor = call(&mut engine, 2, "doctor", json!({}));
    assert_eq!(doctor["git"], engine.tools_available[1]);
    release.send(()).unwrap();
    engine.await_work();
    assert!(matches!(attach.try_recv(), Ok(Ok(Reply::Attach(_, _)))));
}

#[test]
fn failed_registration_prevents_launch_and_releases_reservation() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[gate.build]\nmatch=[]\n").unwrap();
    let database = paths.state.join("vivarium.sqlite3");
    let backend = FakePlatform::default();
    backend.0.lock().unwrap().database = Some(database.clone());
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    let mut agent = row(dir.path());
    agent.ownership = None;
    agent.state = AgentState::Queued;
    engine.put(agent.clone(), None).unwrap();
    let db = rusqlite::Connection::open(database).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_registration BEFORE UPDATE ON agents
         WHEN json_extract(new.record, '$.reason') = 'launch_prepared'
         BEGIN SELECT RAISE(ABORT, 'registration rejected'); END;",
    )
    .unwrap();

    engine.enqueue(&agent).unwrap();
    engine.await_work();
    assert_eq!(backend.0.lock().unwrap().started, 0);
    let failed = engine.get(&agent.id).unwrap();
    assert_eq!(failed.state, AgentState::Error);
    assert!(failed.ownership.is_none());
    db.execute_batch("DROP TRIGGER reject_registration;")
        .unwrap();
    assert_eq!(
        state_reply(&mut engine, "resume", &agent.id),
        AgentState::Running
    );
    assert_eq!(backend.0.lock().unwrap().started, 1);
}

#[test]
fn launch_error_after_release_keeps_ownership_for_restart() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[gate.build]\nmatch=[]\n").unwrap();
    let backend = FakePlatform::default();
    {
        let mut state = backend.0.lock().unwrap();
        state.database = Some(paths.state.join("vivarium.sqlite3"));
        state.fail_after_launch = true;
    }
    let mut engine = Engine::new(backend.clone(), paths.clone()).unwrap();
    let mut agent = row(dir.path());
    agent.ownership = None;
    agent.state = AgentState::Queued;
    engine.put(agent.clone(), None).unwrap();
    engine.enqueue(&agent).unwrap();
    engine.await_work();
    assert!(engine.get(&agent.id).unwrap().ownership.is_some());
    drop(engine);

    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    assert_eq!(
        state_reply(&mut engine, "stop", &agent.id),
        AgentState::Done
    );
    assert_eq!(backend.0.lock().unwrap().started, 1);
}

#[test]
fn confirmed_bootstrap_failure_releases_capacity_and_allows_resume() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(
        &paths.config,
        "[admission]\nmax_agents=1\n[gate.build]\nmatch=[]\n",
    )
    .unwrap();
    let backend = FakePlatform::default();
    backend.0.lock().unwrap().fail_before_spawn = true;
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    let mut agent = row(dir.path());
    agent.state = AgentState::Queued;
    agent.ownership = None;
    engine.put(agent.clone(), None).unwrap();

    engine.enqueue(&agent).unwrap();
    engine.await_work();
    let persisted = engine.store.agents().unwrap().pop().unwrap();
    assert_eq!(persisted.state, AgentState::Error);
    assert!(persisted.ownership.is_none());
    assert_eq!(backend.0.lock().unwrap().started, 0);

    backend.0.lock().unwrap().fail_before_spawn = false;
    assert_eq!(
        state_reply(&mut engine, "resume", &agent.id),
        AgentState::Running
    );
    assert_eq!(backend.0.lock().unwrap().started, 1);
}

#[test]
fn admission_and_gate_use_current_memory_between_ticks() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[gate.build]\nmatch=[]\n").unwrap();
    let backend = FakePlatform::default();
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    let mut agent = row(dir.path());
    agent.state = AgentState::Queued;
    agent.ownership = None;
    engine.put(agent.clone(), None).unwrap();
    engine.enqueue(&agent).unwrap();
    engine.await_work();
    assert_eq!(engine.get(&agent.id).unwrap().state, AgentState::Running);

    let gate_request = json!({"class":"build","argv":["cargo","build"],"cwd":dir.path()});
    engine.tick().unwrap();
    backend.0.lock().unwrap().available = Some(0);
    assert_eq!(
        call(&mut engine, 1, "gate.acquire", gate_request.clone())["status"],
        "waiting"
    );
    {
        let mut state = backend.0.lock().unwrap();
        state.available = Some(3200 * MB);
        state.memory_current = Some(0);
    }
    assert_eq!(
        call(&mut engine, 1, "gate.poll", json!({}))["status"],
        "waiting"
    );
    backend.0.lock().unwrap().memory_current = Some(1500 * MB);
    assert_eq!(
        call(&mut engine, 1, "gate.poll", json!({}))["status"],
        "granted"
    );
    engine.disconnect(1);

    let mut second = row(dir.path());
    second.id = AgentId("second".into());
    second.state = AgentState::Queued;
    second.ownership = None;
    engine.put(second.clone(), None).unwrap();
    backend.0.lock().unwrap().memory_current = Some(0);
    engine.enqueue(&second).unwrap();
    assert_eq!(engine.get(&second.id).unwrap().state, AgentState::Queued);
}

#[test]
fn agent_and_gate_decisions_and_retry_events_report_the_cgroup_bound() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[gate.build]\nmatch=[]\n").unwrap();
    let backend = FakePlatform::default();
    let limit = CgroupMemoryLimit {
        path: "/sys/fs/cgroup/user.slice".into(),
        control: MemoryControl::Max,
        limit_bytes: 4_000 * MB,
        current_bytes: 2_500 * MB,
    };
    backend.0.lock().unwrap().cgroup_limit = Some(limit.clone());
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    let mut agent = row(dir.path());
    agent.state = AgentState::Queued;
    agent.ownership = None;
    engine.put(agent.clone(), None).unwrap();
    engine.enqueue(&agent).unwrap();
    assert_eq!(engine.get(&agent.id).unwrap().state, AgentState::Queued);
    assert_eq!(
        call(
            &mut engine,
            1,
            "gate.acquire",
            json!({"class":"build","argv":["cargo","build"],"cwd":dir.path()})
        )["status"],
        "waiting"
    );
    engine.tick().unwrap();
    assert_eq!(engine.get(&agent.id).unwrap().state, AgentState::Queued);

    let roomy = CgroupMemoryLimit {
        current_bytes: 0,
        ..limit.clone()
    };
    backend.0.lock().unwrap().cgroup_limit = Some(roomy.clone());
    engine.tick().unwrap();
    engine.await_work();
    assert_eq!(engine.get(&agent.id).unwrap().state, AgentState::Running);
    assert_eq!(
        call(&mut engine, 1, "gate.poll", json!({}))["status"],
        "granted"
    );

    let decisions = engine
        .store
        .events(0)
        .unwrap()
        .into_iter()
        .filter_map(|(_, event)| {
            Some((
                event.kind,
                event.reason?,
                event.admission_memory?,
                event.admission_total?,
            ))
        })
        .collect::<Vec<_>>();
    for ((kind, reason, memory, total), (expected_kind, expected_reason, expected_limit)) in
        decisions.iter().zip([
            ("admission", "memory", &limit),
            ("gate_admission", "memory", &limit),
            ("admission", "admitted", &roomy),
            ("gate_admission", "admitted", &roomy),
        ])
    {
        assert_eq!(kind, expected_kind);
        assert_eq!(reason, expected_reason);
        assert_eq!(memory.bytes, expected_limit.remaining_bytes());
        assert_eq!(memory.bound, MemoryBound::Cgroup(expected_limit.clone()));
        assert_eq!(total.bytes, expected_limit.limit_bytes);
        assert_eq!(total.bound, MemoryBound::Cgroup(expected_limit.clone()));
    }
    assert_eq!(decisions.len(), 4);
}

#[test]
fn domain_metrics_unavailable_refuses_admission_and_reports_reason() {
    // D98 (authorized v0.1 expectation change): an unreadable
    // required domain fails closed — no host-bounds fallback.
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    let backend = FakePlatform::default();
    backend.0.lock().unwrap().cgroup_error = true;
    let mut engine = Engine::new(backend, paths).unwrap();
    let sample = engine.admission_memory();
    assert!(sample.domain_metrics_unavailable());
    let decision = engine.admission.check_memory(&sample, None);
    assert_eq!(decision.a_bound, MemoryBound::Unavailable);
    assert!(!decision.fits(), "unavailable domain must refuse admission");
    assert!(engine.logged_cgroup_fallback);
    engine.record_admission("admission", None, "domain_metrics_unavailable", &decision);
    let events = engine.store.events(0).unwrap();
    let fallback = events[0]
        .1
        .admission_fallback_reason
        .as_deref()
        .expect("fallback reason");
    assert!(
        fallback.starts_with("domain_metrics_unavailable"),
        "{fallback}"
    );
    assert!(fallback.contains("memory.current"), "{fallback}");
}

#[test]
fn domain_metrics_unavailable_queues_run_and_gate_until_measurement_recovers() {
    // ADDENDUM 5 regression: cgroup_error -> run queues with reason
    // domain_metrics_unavailable and gate.acquire waits (neither
    // spawns); after the error clears both proceed exactly once;
    // a running agent survives a later measurement failure.
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[gate.build]\nmatch=[]\n").unwrap();
    let backend = FakePlatform::default();
    backend.0.lock().unwrap().cgroup_error = true;
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    let mut agent = row(dir.path());
    agent.state = AgentState::Queued;
    agent.ownership = None;
    engine.put(agent.clone(), None).unwrap();
    engine.enqueue(&agent).unwrap();
    engine.await_work();
    let queued = engine.get(&agent.id).unwrap();
    assert_eq!(
        queued.state,
        AgentState::Queued,
        "run must queue while metrics unavailable"
    );
    assert_eq!(
        queued.reason.as_deref(),
        Some("domain_metrics_unavailable"),
        "{queued:?}"
    );
    assert_eq!(backend.0.lock().unwrap().started, 0, "nothing may spawn");
    assert_eq!(
        call(
            &mut engine,
            1,
            "gate.acquire",
            json!({"class":"build","argv":["cargo","build"],"cwd":dir.path()})
        )["status"],
        "waiting",
        "gate must wait while metrics unavailable"
    );

    // Measurement recovers: tick retries proceed exactly once.
    backend.0.lock().unwrap().cgroup_error = false;
    engine.tick().unwrap();
    engine.await_work();
    assert_eq!(engine.get(&agent.id).unwrap().state, AgentState::Running);
    assert_eq!(backend.0.lock().unwrap().started, 1, "exactly one launch");
    assert_eq!(
        call(&mut engine, 1, "gate.poll", json!({}))["status"],
        "granted",
        "gate proceeds once measurement recovers"
    );
    engine.disconnect(1);

    // A later measurement failure never stops running work.
    backend.0.lock().unwrap().cgroup_error = true;
    engine.tick().unwrap();
    assert_eq!(
        engine.get(&agent.id).unwrap().state,
        AgentState::Running,
        "running workloads survive measurement failure"
    );
}

#[test]
fn doctor_reports_the_domain_that_binds_after_headroom() {
    use vivarium_core::admission::AdmissionBounds;

    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[admission]\nheadroom=0.25\n").unwrap();
    let backend = FakePlatform::default();
    let limit = empty_cgroup(4_000 * MB);
    {
        let mut state = backend.0.lock().unwrap();
        state.available = Some(4_500 * MB);
        state.cgroup_limit = Some(limit);
    }
    let mut engine = Engine::new(backend, paths).unwrap();
    let Reply::Value(status) = engine.handle(0, "doctor", json!({})).unwrap() else {
        panic!("expected doctor response");
    };
    let bounds: AdmissionBounds = serde_json::from_value(status["admission"].clone()).unwrap();
    assert_eq!(bounds.available.bound, MemoryBound::MemAvailable);
    assert_eq!(bounds.available.bytes, i128::from(4_500 * MB));
    assert_eq!(bounds.total.bound, MemoryBound::MemTotal);
    assert_eq!(bounds.total.bytes, 8_000 * MB);
}

const OVERSIZED_RESERVATION: &str = "Reservation of 3000.00 MiB exceeds admission capacity of 2176.00 MiB. Lower memory_reserve_mb, raise the cgroup memory limit, or reduce headroom.";

fn empty_cgroup(limit_bytes: u64) -> CgroupMemoryLimit {
    CgroupMemoryLimit {
        path: "/sys/fs/cgroup/user.slice".into(),
        control: MemoryControl::Max,
        limit_bytes,
        current_bytes: 0,
    }
}

#[test]
fn run_rejects_an_oversized_reservation_before_persisting_or_launching() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    assert!(Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir.path())
        .status()
        .unwrap()
        .success());
    let backend = FakePlatform::default();
    backend.0.lock().unwrap().cgroup_limit = Some(empty_cgroup(2560 * MIB));
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    let error = request(
        &mut engine,
        "run",
        json!({
            "agent": "codex",
            "repo": dir.path(),
            "memory_reserve_bytes": 3000 * MIB,
            "request_id": "oversized-run",
        }),
    )
    .unwrap_err();
    assert_eq!(error.message, OVERSIZED_RESERVATION);
    assert!(engine.agents.is_empty());
    assert!(engine.store.agents().unwrap().is_empty());
    assert!(engine.store.events(0).unwrap().is_empty());
    assert!(!engine.admission.has_queued());
    let state = backend.0.lock().unwrap();
    assert_eq!(state.worktrees_created, 0);
    assert_eq!(state.started, 0);
}

#[test]
fn resume_rejects_an_oversized_reservation_without_changing_the_stopped_agent() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    let backend = FakePlatform::default();
    backend.0.lock().unwrap().cgroup_limit = Some(empty_cgroup(2560 * MIB));
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    let mut agent = row(dir.path());
    agent.state = AgentState::Done;
    agent.ownership = None;
    agent.estimate = 3000 * MIB;
    engine.put(agent.clone(), None).unwrap();
    let before = json!(engine.store.agents().unwrap());
    let error = request(
        &mut engine,
        "resume",
        json!({"id": agent.id, "request_id": "oversized-resume"}),
    )
    .unwrap_err();
    assert_eq!(error.message, OVERSIZED_RESERVATION);
    assert_eq!(json!(engine.get(&agent.id).unwrap()), before[0]);
    assert_eq!(json!(engine.store.agents().unwrap()), before);
    assert!(engine.store.events(0).unwrap().is_empty());
    assert!(!engine.admission.has_queued());
    assert!(!engine.generations.contains_key(&agent.id));
    let state = backend.0.lock().unwrap();
    assert_eq!(state.worktrees_created, 0);
    assert_eq!(state.started, 0);
}

#[test]
fn run_admits_a_reservation_equal_to_capacity() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[gate.build]\nmatch=[]\n").unwrap();
    let backend = FakePlatform::default();
    backend.0.lock().unwrap().cgroup_limit = Some(empty_cgroup(2560 * MIB));
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    let agent = engine
        .run(
            Run {
                agent: "codex".into(),
                memory_reserve_bytes: Some(2176 * MIB),
                ..Run::default()
            },
            dir.path().to_owned(),
            Config::default(),
        )
        .unwrap();
    engine.await_work();
    assert_eq!(engine.get(&agent.id).unwrap().state, AgentState::Running);
    let state = backend.0.lock().unwrap();
    assert_eq!(state.worktrees_created, 1);
    assert_eq!(state.started, 1);
}

#[test]
fn queued_oversized_reservations_keep_their_diagnostic_and_do_not_block_retries() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(
        &paths.config,
        "[admission]\nbackfill_limit=0\n[gate.build]\nmatch=[]\n",
    )
    .unwrap();
    let backend = FakePlatform::default();
    backend.0.lock().unwrap().available = Some(0);
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    let submit = |engine: &mut Engine<FakePlatform>, memory_reserve_bytes| {
        engine
            .run(
                Run {
                    agent: "codex".into(),
                    memory_reserve_bytes,
                    ..Run::default()
                },
                dir.path().to_owned(),
                Config::default(),
            )
            .unwrap()
    };
    let head = submit(&mut engine, Some(3000 * MIB));
    let waiting = submit(&mut engine, Some(3000 * MIB));
    let small = submit(&mut engine, None);
    assert_eq!(waiting.reason.as_deref(), Some("queue_order"));

    backend.0.lock().unwrap().cgroup_limit = Some(empty_cgroup(2560 * MIB));
    engine.tick().unwrap();
    let ls = call(&mut engine, 1, "ls", json!({}));
    let waiting_view = ls
        .as_array()
        .unwrap()
        .iter()
        .find(|agent| agent["id"] == waiting.id.0)
        .unwrap();
    let diagnostic = format!("reservation_exceeds_capacity ({OVERSIZED_RESERVATION})");
    assert_eq!(waiting_view["reason"], diagnostic);
    let found = engine
        .store
        .events(0)
        .unwrap()
        .into_iter()
        .any(|(_, event)| {
            event.agent.as_ref() == Some(&waiting.id)
                && event.reason.as_deref() == Some("reservation_exceeds_capacity")
                && event.diagnostic.as_deref() == Some(OVERSIZED_RESERVATION)
        });
    assert!(found);
    let resume_error = request(
        &mut engine,
        "resume",
        json!({"id": waiting.id, "request_id": "queued-resume"}),
    )
    .unwrap_err();
    assert_eq!(resume_error.message, OVERSIZED_RESERVATION);
    assert!(engine.get(&waiting.id).unwrap().resume_requests.is_empty());

    backend.0.lock().unwrap().available = None;
    engine.tick().unwrap();
    engine.await_work();
    assert_eq!(engine.get(&small.id).unwrap().state, AgentState::Running);
    for id in [&head.id, &waiting.id] {
        let row = engine.get(id).unwrap();
        assert_eq!(row.state, AgentState::Queued);
        assert_eq!(row.reason.as_deref(), Some(diagnostic.as_str()));
    }

    backend.0.lock().unwrap().cgroup_limit = Some(CgroupMemoryLimit {
        current_bytes: 4000 * MIB,
        ..empty_cgroup(4000 * MIB)
    });
    engine.tick().unwrap();
    for (id, reason) in [(&head.id, "memory"), (&waiting.id, "queue_order")] {
        let row = engine.get(id).unwrap();
        assert_eq!(row.state, AgentState::Queued);
        assert_eq!(row.reason.as_deref(), Some(reason));
    }
}

#[test]
fn run_rpc_keeps_toml_parse_details_as_the_local_cause() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    assert!(Command::new("git")
        .arg("init")
        .arg("-q")
        .current_dir(dir.path())
        .status()
        .unwrap()
        .success());
    let mut engine = Engine::new(FakePlatform::default(), paths.clone()).unwrap();
    let private_text = "private_config_text";
    std::fs::write(
        &paths.config,
        format!("[admission]\nheadroom = \"{private_text}\n"),
    )
    .unwrap();
    let local = load_config(&paths.config, None).unwrap_err();
    assert!(format!("{local:#}").contains(private_text));
    let error = call_rpc(
        &mut engine,
        1,
        "run",
        json!({"agent": "codex", "repo": dir.path()}),
    )
    .unwrap_err();
    assert_eq!(error.message, "invalid vivarium config");
}

#[test]
fn resource_settings_resolve_each_source_and_persist_the_effective_values() {
    use ResourceSource::*;
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    let backend = FakePlatform::default();
    backend.0.lock().unwrap().available = Some(0);
    let mut engine = Engine::new(backend, paths).unwrap();
    let repo = dir.path().to_owned();
    let global = "[agents.codex]\nmemory_reserve_mb=1200\nmemory_max_mb=2500\ncpu_weight=700\ncpu_max=2\npriority=\"background\"";
    let local = "[agents.codex]\nmemory_reserve_mb=1300\nmemory_max_mb=2200\ncpu_max=\"150%\"";
    let partial = "[agents.codex]\nmemory_reserve_mb=1300\ncpu_max=0.5";
    let all_cli = Run {
        memory_reserve_bytes: Some(1400 * MIB),
        memory_max_bytes: Some(3000 * MIB),
        cpu_weight: Some(500),
        cpu_max: Some(2.5),
        priority: Some(Priority::Background),
        ..Run::default()
    };

    for (global, local, cli, sources, values) in [
        (
            None,
            None,
            Run::default(),
            [Default; 5],
            (1500 * MB, 3000 * MB, None, None, Priority::Interactive),
        ),
        (
            Some(global),
            None,
            Run::default(),
            [Global; 5],
            (
                1200 * MIB,
                2500 * MIB,
                Some(700),
                Some((200_000, 100_000)),
                Priority::Background,
            ),
        ),
        (
            Some(global),
            Some(local),
            Run::default(),
            [Repo, Repo, Global, Repo, Global],
            (
                1300 * MIB,
                2200 * MIB,
                Some(700),
                Some((150_000, 100_000)),
                Priority::Background,
            ),
        ),
        (
            Some(global),
            Some(local),
            all_cli,
            [Cli; 5],
            (
                1400 * MIB,
                3000 * MIB,
                Some(500),
                Some((250_000, 100_000)),
                Priority::Background,
            ),
        ),
        (
            Some(global),
            Some(partial),
            Run {
                cpu_weight: Some(800),
                ..Run::default()
            },
            [Repo, Global, Cli, Repo, Global],
            (
                1300 * MIB,
                2500 * MIB,
                Some(800),
                Some((50_000, 100_000)),
                Priority::Background,
            ),
        ),
    ] {
        let config = Config::from_toml(global, local).unwrap();
        let view = engine
            .run(
                Run {
                    agent: "codex".into(),
                    ..cli
                },
                repo.clone(),
                config,
            )
            .unwrap();
        assert_eq!(
            (
                view.memory_reserve_bytes,
                view.memory_max_bytes,
                view.cpu_weight,
                view.cpu_max,
                view.priority
            ),
            values
        );
        let [memory_reserve, memory_max, cpu_weight, cpu_max, priority] = sources;
        assert_eq!(
            view.resource_sources,
            ResourceSources {
                memory_reserve,
                memory_max,
                cpu_weight,
                cpu_max,
                priority
            }
        );
        assert_eq!(
            engine.store.agent(&view.id).unwrap().resource_sources,
            view.resource_sources
        );
        engine.admission.cancel(&view.id);
    }
}

#[test]
fn repo_reserve_only_raises_the_trusted_or_automatic_estimate() {
    use ResourceSource::*;
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    let backend = FakePlatform::default();
    backend.0.lock().unwrap().available = Some(0);
    let mut engine = Engine::new(backend, paths).unwrap();
    let repo = dir.path().to_owned();

    for (history, global, floor, cli, expected) in [
        (false, None, 800, None, (1500 * MB, Default)),
        (false, None, 1600, None, (1600 * MIB, Repo)),
        (true, None, 1600, None, (2000 * MIB, History)),
        (true, None, 2000, None, (2000 * MIB, History)),
        (true, None, 2200, None, (2200 * MIB, Repo)),
        (true, None, 2200, Some(900 * MIB), (900 * MIB, Cli)),
        (
            true,
            Some("agents.codex.memory_reserve_mb = 1200"),
            800,
            None,
            (1200 * MIB, Global),
        ),
        (
            true,
            Some("agents.codex.memory_reserve_mb = 1200"),
            1400,
            None,
            (1400 * MIB, Repo),
        ),
        (
            true,
            Some("admission.estimate_min_mb = 1600\nagents.codex.memory_reserve_mb = 1200"),
            1400,
            None,
            (1600 * MB, Global),
        ),
    ] {
        if history {
            let signature = CommandSignature::new(&repo, &["codex".into()]);
            engine
                .store
                .sample(
                    &signature_string(&signature).unwrap(),
                    &Sample {
                        peak_bytes: 2000 * MIB,
                        cpu_usec: 10,
                        memory_source: UsageSource::Cgroup,
                        cpu_source: UsageSource::Wait4,
                    },
                )
                .unwrap();
        }
        let local = format!("agents.codex.memory_reserve_mb = {floor}");
        let result = engine
            .run(
                Run {
                    agent: "codex".into(),
                    memory_reserve_bytes: cli,
                    ..Run::default()
                },
                repo.clone(),
                Config::from_toml(global, Some(&local)).unwrap(),
            )
            .unwrap();
        assert_eq!(
            (
                result.memory_reserve_bytes,
                result.resource_sources.memory_reserve
            ),
            expected
        );
        assert!(engine.admission.cancel(&result.id));
    }

    let config = Config::from_toml(
        None,
        Some("[agents.codex]\nmemory_reserve_mb = 900\nmemory_max_mb = 1000"),
    )
    .unwrap();
    let capped = engine
        .run(
            Run {
                agent: "codex".into(),
                ..Run::default()
            },
            repo,
            config,
        )
        .unwrap();
    assert_eq!(capped.memory_reserve_bytes, 1000 * MIB);
    assert_eq!(capped.resource_sources.memory_reserve, History);
    assert_eq!(capped.resource_sources.memory_max, Repo);
}

#[test]
fn manual_memory_max_caps_an_automatic_reserve_only_with_a_delegated_controller() {
    for process_group in [false, true] {
        let dir = TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        std::fs::write(&paths.config, "[gate.build]\nmatch=[]\n").unwrap();
        let backend = FakePlatform::default();
        backend.0.lock().unwrap().process_group = process_group;
        let mut engine = Engine::new(backend, paths).unwrap();
        let config = Config::default();
        let default_estimate = config.admission.estimate_bytes(None);
        let cap = 700 * MIB;
        assert!(cap < default_estimate);
        let view = engine
            .run(
                Run {
                    agent: "codex".into(),
                    memory_max_bytes: Some(cap),
                    ..Run::default()
                },
                dir.path().to_owned(),
                config,
            )
            .unwrap();
        engine.await_work();
        let agent = engine.store.agent(&view.id).unwrap();
        assert_eq!(
            agent.estimate,
            if process_group { default_estimate } else { cap }
        );
        assert_eq!(agent.memory_max, cap);
        assert_eq!(agent.state, AgentState::Running);
    }
}

#[test]
fn bad_resource_values_fail_before_getting_a_queue_ticket() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    let mut engine = Engine::new(FakePlatform::default(), paths).unwrap();
    for (run, message) in [
        (
            Run {
                memory_reserve_bytes: Some(0),
                ..Run::default()
            },
            "at least 1 MiB",
        ),
        (
            Run {
                memory_reserve_bytes: Some(MIB - 1),
                ..Run::default()
            },
            "at least 1 MiB",
        ),
        (
            Run {
                memory_max_bytes: Some(63 * MIB),
                ..Run::default()
            },
            "--memory-max must be at least 64 MiB",
        ),
        (
            Run {
                memory_reserve_bytes: Some(65 * MIB),
                memory_max_bytes: Some(64 * MIB),
                ..Run::default()
            },
            "at least the memory reserve",
        ),
        (
            Run {
                cpu_weight: Some(10_001),
                ..Run::default()
            },
            "between 1 and 10000",
        ),
        (
            Run {
                cpu_weight: Some(0),
                ..Run::default()
            },
            "between 1 and 10000",
        ),
        (
            Run {
                cpu_max: Some(4.1),
                ..Run::default()
            },
            "exceeds the 4 available CPU cores",
        ),
        (
            Run {
                cpu_max: Some(0.049),
                ..Run::default()
            },
            "--cpu-max must be at least 0.05 cores",
        ),
    ] {
        let err = engine
            .run(
                Run {
                    agent: "codex".into(),
                    ..run
                },
                dir.path().to_owned(),
                Config::default(),
            )
            .unwrap_err();
        assert!(err.to_string().contains(message), "{err}");
        assert!(!engine.admission.has_queued());
        assert!(engine.store.agents().unwrap().is_empty());
    }
}

#[test]
fn manual_reserve_uses_the_memory_ledger_and_respects_capacity_and_pressure() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(
        &paths.config,
        "[admission]\nmax_agents=1\n[gate.build]\nmatch=[]",
    )
    .unwrap();
    let backend = FakePlatform::default();
    backend.0.lock().unwrap().available = Some(1200 * MB + 2 * MIB - 1);
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    let config = Config::from_toml(Some("[admission]\nestimate_min_mb=2"), None).unwrap();
    let run = || Run {
        agent: "codex".into(),
        memory_reserve_bytes: Some(2 * MIB),
        ..Run::default()
    };
    let repo = dir.path().to_owned();

    let memory = engine.run(run(), repo.clone(), config.clone()).unwrap();
    assert_eq!(memory.reason.as_deref(), Some("memory"));
    engine.admission.cancel(&memory.id);
    backend.0.lock().unwrap().available = Some(1200 * MB + 2 * MIB);

    engine.admission.set_blocked(true);
    let blocked = engine.run(run(), repo.clone(), config.clone()).unwrap();
    assert_eq!(blocked.reason.as_deref(), Some("pressure"));
    engine.admission.set_blocked(false);
    assert_eq!(
        engine.resume(&blocked.id, None).unwrap().state,
        AgentState::Starting
    );
    engine.await_work();
    let at_capacity = engine.run(run(), repo, config).unwrap();
    assert_eq!(at_capacity.reason.as_deref(), Some("max_agents"));

    let floored = Config::from_toml(Some("[admission]\nestimate_min_mb=3"), None).unwrap();
    let view = engine.run(run(), dir.path().to_owned(), floored).unwrap();
    assert_eq!(view.memory_reserve_bytes, 3 * MB);
}

#[test]
fn pressure_applies_stricter_cpu_limits_and_restores_the_manual_values() {
    use vivarium_core::pressure::Action;
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    let backend = FakePlatform::default();
    backend.0.lock().unwrap().owned = true;
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    let mut agent = row(dir.path());
    agent.cpu_weight = Some(25);
    agent.cpu_max = Some((150_000, 100_000));
    let id = agent.id.clone();
    engine.put(agent, None).unwrap();
    for (weight, quota, expected) in [
        (Some(50), Some((100_000, 100_000)), (25, (100_000, 100_000))),
        (Some(10), Some((200_000, 100_000)), (10, (150_000, 100_000))),
        (None, None, (25, (150_000, 100_000))),
    ] {
        engine
            .start_pressure(
                &id,
                vec![
                    Action::SetAgentCpuWeight(id.clone(), weight),
                    Action::SetAgentCpuMax(id.clone(), quota),
                ],
            )
            .unwrap();
        engine.await_work();
        let state = backend.0.lock().unwrap();
        assert_eq!(
            (state.cpu_weight.unwrap(), state.cpu_max.unwrap()),
            expected
        );
    }
    assert!(!engine
        .store
        .events(0)
        .unwrap()
        .iter()
        .any(|(_, event)| event.kind == "enforcement_failed"));
}

#[test]
fn resume_checks_stored_provider_against_trusted_config() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[gate.build]\nmatch=[]\n").unwrap();
    let trusted = &Config::default().agents["codex"];
    let backend = FakePlatform::default();
    for (id, provider, cmd, hooks, allowed) in [
        (
            "a000",
            "codex",
            "./repo-era-command",
            trusted.hooks.as_deref(),
            false,
        ),
        ("a001", "codex", trusted.cmd.as_str(), None, false),
        (
            "a002",
            "removed",
            trusted.cmd.as_str(),
            trusted.hooks.as_deref(),
            false,
        ),
        (
            "a003",
            "codex",
            trusted.cmd.as_str(),
            trusted.hooks.as_deref(),
            true,
        ),
    ] {
        let mut agent = row(dir.path());
        agent.id = AgentId(id.into());
        agent.provider = provider.into();
        agent.command = Some(AgentConfig {
            cmd: cmd.into(),
            hooks: hooks.map(str::to_owned),
            ..trusted.clone()
        });
        agent.state = AgentState::Done;
        agent.ownership = None;
        agent.worktree = None;
        Store::open(&paths.state.join("vivarium.sqlite3"))
            .unwrap()
            .save(&agent, None)
            .unwrap();
        let mut engine = Engine::new(backend.clone(), paths.clone()).unwrap();
        let result = request(&mut engine, "resume", json!({"id": agent.id}));
        let stored = engine.store.agent(&agent.id).unwrap();
        let backend = backend.0.lock().unwrap();
        if allowed {
            assert!(result.is_ok());
            assert_eq!(stored.state, AgentState::Running);
            assert_eq!(backend.started, 1);
            assert_eq!(backend.worktrees_created, 1);
        } else {
            let error = result.unwrap_err();
            assert!(error.message.contains(&format!(
                "Trusted command or hooks for agent '{provider}' changed or were removed"
            )));
            assert_eq!(stored.state, AgentState::Error);
            assert_eq!(stored.reason.as_deref(), Some("provider_changed"));
            assert_eq!(backend.started, 0);
            assert_eq!(backend.worktrees_created, 0);
        }
    }
}

#[test]
fn queue_retry_refuses_a_provider_changed_after_submission() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    let backend = FakePlatform::default();
    backend.0.lock().unwrap().available = Some(0);
    let mut engine = Engine::new(backend.clone(), paths.clone()).unwrap();
    let view = engine
        .run(
            Run {
                agent: "codex".into(),
                ..Run::default()
            },
            dir.path().to_owned(),
            Config::default(),
        )
        .unwrap();
    assert_eq!(view.state, AgentState::Queued);
    std::fs::write(&paths.config, "[agents.codex]\ncmd=\"new-command\"\n").unwrap();
    backend.0.lock().unwrap().available = None;
    engine.tick().unwrap();
    engine.await_work();

    let agent = engine.store.agent(&view.id).unwrap();
    assert_eq!(agent.state, AgentState::Error);
    assert_eq!(agent.reason.as_deref(), Some("provider_changed"));
    assert!(!engine.admission.has_queued());
    let error = request(&mut engine, "resume", json!({"id": view.id})).unwrap_err();
    assert_eq!(
        error.message,
        "Trusted command or hooks for agent 'codex' changed or were removed. Restore the previous trusted config or start a new agent."
    );
    let backend = backend.0.lock().unwrap();
    assert_eq!(backend.started, 0);
    assert_eq!(backend.worktrees_created, 0);
}

#[test]
fn resume_keeps_the_stored_resources_and_readmits_after_config_edits() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    let global = "[gate.build]\nmatch=[]\n[agents.codex]\nmemory_reserve_mb=1200\nmemory_max_mb=2500\ncpu_weight=700\ncpu_max=2\npriority=\"background\"";
    std::fs::write(&paths.config, global).unwrap();
    let backend = FakePlatform::default();
    let mut engine = Engine::new(backend.clone(), paths.clone()).unwrap();
    let view = engine
        .run(
            Run {
                agent: "codex".into(),
                cpu_weight: Some(300),
                ..Run::default()
            },
            dir.path().to_owned(),
            Config::from_toml(Some(global), None).unwrap(),
        )
        .unwrap();
    engine.await_work();
    assert_eq!(state_reply(&mut engine, "stop", &view.id), AgentState::Done);
    std::fs::write(&paths.config, "[gate.build]\nmatch=[]\n[agents.codex]\nmemory_reserve_mb=1\nmemory_max_mb=64\ncpu_weight=5\ncpu_max=0.5\npriority=\"interactive\"").unwrap();
    drop(engine);

    backend.0.lock().unwrap().available = Some(1500 * MB);
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    let resumed = engine.resume(&view.id, None).unwrap();
    assert_eq!(resumed.state, AgentState::Queued);
    assert_eq!(resumed.reason.as_deref(), Some("memory"));
    assert_eq!(resumed.resource_sources, view.resource_sources);
    assert_eq!(resumed.priority, Priority::Background);
    assert_eq!(resumed.memory_reserve_bytes, 1200 * MIB);
    assert_eq!(resumed.memory_max_bytes, 2500 * MIB);
    assert_eq!(backend.0.lock().unwrap().started, 1);

    backend.0.lock().unwrap().available = Some(7000 * MB);
    assert_eq!(
        engine.resume(&view.id, None).unwrap().state,
        AgentState::Starting
    );
    engine.await_work();
    let backend = backend.0.lock().unwrap();
    assert_eq!(backend.started, 2);
    assert_eq!(backend.launch_limits[0], backend.launch_limits[1]);
    assert_eq!(
        backend.launch_limits[1],
        Limits {
            memory_max: Some(2500 * MIB),
            cpu_weight: Some(300),
            cpu_max: Some((200_000, 100_000)),
            ..Limits::default()
        }
    );
}

#[test]
fn recovery_keeps_a_live_scope_capped_when_new_launches_use_fallback() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[gate.build]\nmatch=[]\n").unwrap();
    let backend = FakePlatform::default();
    let mut engine = Engine::new(backend.clone(), paths.clone()).unwrap();
    let cap = 700 * MIB;
    let submit = |engine: &mut Engine<FakePlatform>| {
        let agent = engine
            .run(
                Run {
                    agent: "codex".into(),
                    memory_max_bytes: Some(cap),
                    ..Run::default()
                },
                dir.path().to_owned(),
                Config::default(),
            )
            .unwrap();
        engine.await_work();
        assert_eq!(agent.memory_reserve_bytes, cap);
        agent.id
    };
    let live = submit(&mut engine);
    let stopped = submit(&mut engine);
    assert_eq!(state_reply(&mut engine, "stop", &stopped), AgentState::Done);
    let mut legacy = engine.get(&stopped).unwrap();
    legacy.id = AgentId("legacy".into());
    legacy.uncapped_estimate = None;
    engine.put(legacy.clone(), None).unwrap();
    drop(engine);

    {
        let mut state = backend.0.lock().unwrap();
        state.process_group = true;
        state.available = Some(2600 * MB);
        state.exited = false;
        state.owned = true;
    }
    let mut engine = Engine::new(backend, paths).unwrap();
    let reserve = Config::default().admission.estimate_bytes(None);
    let sample = engine.admission_memory();
    let account = engine.admission.check_memory(&sample, None);
    assert_eq!(account.running.len(), 1);
    assert_eq!(account.running[0].r_bytes, cap);
    // The legacy row also has a completed 2200 MB history sample from the
    // stop above. The original row retains its exact submission estimate.
    for (id, expected) in [(&stopped, reserve), (&legacy.id, 2200 * MB)] {
        let resumed = engine.resume(id, None).unwrap();
        assert_eq!(resumed.state, AgentState::Queued);
        assert_eq!(resumed.memory_reserve_bytes, expected);
        assert_eq!(resumed.memory_max_bytes, cap);
        assert_eq!(
            engine.store.agent(id).unwrap().uncapped_estimate,
            Some(expected)
        );
    }
    assert_eq!(engine.store.agent(&live).unwrap().estimate, cap);
}

#[test]
fn recovery_with_delegation_uses_the_persisted_scoped_launch_fact() {
    use crate::store::AgentLaunch;
    use vivarium_core::admission::ReservationId;

    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    let cap = 700 * MIB;
    let uncapped = 1500 * MB;
    let scenarios = [
        ("scoped", Some(true), cap),
        ("fallback", Some(false), uncapped),
        ("legacy", None, uncapped),
    ];
    let mut store = Store::open(&paths.state.join("vivarium.sqlite3")).unwrap();
    for (id, scoped, _) in scenarios {
        let mut agent = row(dir.path());
        agent.id = AgentId(id.into());
        agent.ownership = Some(record(id, dir.path()));
        agent.estimate = cap;
        agent.uncapped_estimate = Some(uncapped);
        agent.memory_max = cap;
        agent.resource_sources.memory_reserve = ResourceSource::Default;
        agent.resource_sources.memory_max = ResourceSource::Cli;
        agent.launch = scoped.map(|scoped| AgentLaunch {
            seq: 1,
            scoped,
            start_events: None,
        });
        store.save(&agent, None).unwrap();
    }
    drop(store);

    let mut engine = Engine::new(FakePlatform::default(), paths).unwrap();
    let sample = engine.admission_memory();
    let account = engine.admission.check_memory(&sample, None);
    assert_eq!(account.running.len(), scenarios.len());
    for (id, _, expected) in scenarios {
        let id = AgentId(id.into());
        assert_eq!(engine.store.agent(&id).unwrap().estimate, expected);
        let reservation = ReservationId::Agent(id);
        assert_eq!(
            account
                .running
                .iter()
                .find(|usage| usage.id == reservation)
                .unwrap()
                .r_bytes,
            expected
        );
    }
}

#[test]
fn history_records_launch_and_exit_events_and_bounds_only_the_same_binary_and_agent() {
    use std::os::unix::fs::PermissionsExt;

    for expected in [
        SampleOutcome::Clean,
        SampleOutcome::Limited,
        SampleOutcome::Evicted,
        SampleOutcome::OomKilled,
        SampleOutcome::Unknown,
    ] {
        let dir = TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        let binary = dir.path().join("test-agent");
        std::fs::write(&binary, "fixture").unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        let config = format!(
            "[gate.build]\nmatch=[]\n[admission]\nestimate_gamma=1.2\n[agents.codex]\ncmd={:?}\n[agents.alternate]\ncmd={:?}",
            binary, binary,
        );
        std::fs::write(&paths.config, &config).unwrap();
        let config = Config::from_toml(Some(&config), None).unwrap();
        let repo = dir.path().to_owned();
        let limit = 2750 * MIB;
        let initial = MemoryEvents {
            max: 4,
            oom: 3,
            oom_kill: 2,
            oom_group_kill: 1,
            memory_max: Some(limit),
        };
        let backend = FakePlatform::default();
        {
            let mut state = backend.0.lock().unwrap();
            state.process_group = expected == SampleOutcome::Unknown;
            state.memory_events = (!state.process_group).then_some(initial);
        }
        let mut engine = Engine::new(backend.clone(), paths).unwrap();
        let run = |agent: &str| Run {
            agent: agent.into(),
            ..Run::default()
        };
        let launched = engine
            .run(
                Run {
                    memory_max_bytes: Some(limit),
                    ..run("codex")
                },
                repo.clone(),
                config.clone(),
            )
            .unwrap();
        engine.await_work();
        let agent = engine.get(&launched.id).unwrap();
        assert_eq!(agent.state, AgentState::Running);
        assert_eq!(
            agent.launch.as_ref().unwrap().start_events,
            (expected != SampleOutcome::Unknown).then_some(initial),
        );

        if expected == SampleOutcome::Evicted {
            let mut agent = agent;
            engine.store.snapshot(&agent.id, 1, &timestamp()).unwrap();
            agent.stop_intent = Some(StopIntent {
                state: AgentState::Evicted,
                reason: "memory_pressure".into(),
                checkpoint: Some(1),
                started: true,
            });
            engine.put(agent.clone(), None).unwrap();
            engine.queue_stop(agent, &mut Vec::new()).unwrap();
        } else {
            {
                let mut state = backend.0.lock().unwrap();
                state.exited = true;
                state.owned = false;
                state.normal_exit = Some(expected == SampleOutcome::Clean);
                if expected == SampleOutcome::Limited {
                    state.memory_events = Some(MemoryEvents {
                        max: initial.max + 1,
                        ..initial
                    });
                }
                if expected == SampleOutcome::OomKilled {
                    state.memory_events = Some(MemoryEvents {
                        oom_group_kill: initial.oom_group_kill + 1,
                        ..initial
                    });
                }
            }
            engine.start_monitor(agent).unwrap();
        }
        engine.await_work();

        let provider = &config.agents["codex"];
        let (signature, legacy) = agent_signatures(&repo, "codex", provider).unwrap();
        let identity = binary_identity(&repo, &provider.cmd).unwrap();
        let samples = engine
            .store
            .bound_samples(&signature, &identity, 5)
            .unwrap();
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].outcome, expected);
        let finished = engine.store.agent(&launched.id).unwrap();
        assert_eq!(engine.view(&finished).outcome, Some(expected));
        if expected == SampleOutcome::OomKilled {
            assert_eq!(finished.state, AgentState::Error);
        }
        assert_eq!(
            engine.store.agent_peaks(&signature, &legacy).unwrap(),
            match expected {
                SampleOutcome::Clean | SampleOutcome::Unknown => vec![2200 * MB],
                _ => vec![],
            }
        );

        if matches!(expected, SampleOutcome::Limited | SampleOutcome::OomKilled) {
            let mut raised_max = run("codex");
            raised_max.memory_max_bytes = Some(6_000 * MB);
            let next = |run: &Run| {
                engine
                    .agent_estimate(
                        &run.agent,
                        &repo,
                        &config,
                        &config.agents[&run.agent],
                        8_000 * MB,
                        work::run_binary(run, &repo, &config).as_ref(),
                    )
                    .unwrap()
            };
            // The original manual max still caps the bound with a higher
            // maximum on the next run and a gamma above one.
            assert_eq!(next(&raised_max), (limit, ResourceSource::History));
            assert_eq!(
                next(&run("alternate")),
                (1800 * MB, ResourceSource::Default)
            );
            assert!(engine
                .store
                .bound_samples(&signature, &identity, 0)
                .unwrap()
                .is_empty());
            for changed in [
                vivarium_core::history::BinaryIdentity {
                    size: identity.size + 1,
                    ..identity.clone()
                },
                vivarium_core::history::BinaryIdentity {
                    mtime_nanos: identity.mtime_nanos + 1,
                    ..identity.clone()
                },
                vivarium_core::history::BinaryIdentity {
                    path: repo.join("moved"),
                    ..identity.clone()
                },
            ] {
                assert!(engine
                    .store
                    .bound_samples(&signature, &changed, 5)
                    .unwrap()
                    .is_empty());
            }
            std::fs::write(&binary, "a different fixture").unwrap();
            assert_eq!(next(&raised_max), (1800 * MB, ResourceSource::Default));
        }
    }
}

#[test]
fn history_quantile_inflation_and_minimum_change_the_agent_estimate() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    let backend = FakePlatform::default();
    backend.0.lock().unwrap().available = Some(0);
    let mut engine = Engine::new(backend, paths).unwrap();
    let repo = dir.path().to_owned();
    let signature = CommandSignature::new(&repo, &["codex".into()]);
    for n in 1..=10 {
        engine
            .store
            .sample(
                &signature_string(&signature).unwrap(),
                &Sample {
                    peak_bytes: n * 100 * MB,
                    cpu_usec: 10,
                    memory_source: UsageSource::Cgroup,
                    cpu_source: UsageSource::Wait4,
                },
            )
            .unwrap();
    }

    for (settings, expected_mb) in [
        ("", 900),
        ("estimate_quantile = 0.95", 1000),
        ("estimate_gamma = 1.2", 1080),
        (
            "estimate_quantile = 0.5\nestimate_gamma = 1.2\nestimate_min_mb = 650",
            650,
        ),
    ] {
        let toml = format!("[admission]\n{settings}");
        let config = Config::from_toml(Some(&toml), None).unwrap();
        let run = Run {
            agent: "codex".into(),
            repo: repo.clone(),
            priority: Some(Priority::Interactive),
            ..Run::default()
        };
        let agent = engine.run(run, repo.clone(), config).unwrap();
        let stored = engine.get(&agent.id).unwrap();
        assert_eq!(stored.state, AgentState::Queued);
        assert_eq!(stored.estimate, expected_mb * MB);
        assert_eq!(
            agent.resource_sources.memory_reserve,
            ResourceSource::History
        );
        assert_eq!(agent.resource_sources.memory_max, ResourceSource::Default);
        assert_eq!(stored.memory_max, 2 * expected_mb * MB);
        let decision = engine
            .admission
            .retry_next(AdmissionSample::UNAVAILABLE)
            .unwrap();
        assert_eq!(decision.id, agent.id);
        assert_eq!(decision.memory.r_new_bytes, expected_mb * MB);
        assert!(engine.admission.cancel(&agent.id));
    }
}

#[test]
fn stopped_agents_remove_shims_and_can_resume() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[gate.build]\nmatch=[]\n").unwrap();
    let backend = FakePlatform::default();
    backend.0.lock().unwrap().owned = true;
    let mut engine = Engine::new(backend, paths.clone()).unwrap();
    let agent = row(dir.path());
    engine.put(agent.clone(), None).unwrap();
    let shims = paths.runtime.join("shims");
    let owned = shims.join(&agent.id.0);
    let other = shims.join("other");
    std::fs::create_dir_all(&owned).unwrap();
    std::fs::create_dir(&other).unwrap();

    assert_eq!(
        state_reply(&mut engine, "stop", &agent.id),
        AgentState::Done
    );
    assert!(!owned.exists());
    assert!(other.is_dir());
    let retired = paths.runtime.join(RETIRED_SHIMS);
    assert!(std::fs::read_dir(retired).unwrap().next().is_none());
    assert_eq!(
        state_reply(&mut engine, "resume", &agent.id),
        AgentState::Running
    );
    assert!(owned.is_dir());
}

#[test]
fn overlapping_throttles_clear_independently() {
    use vivarium_core::pressure::Action;

    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    let backend = FakePlatform::default();
    backend.0.lock().unwrap().owned = true;
    let mut engine = Engine::new(backend.clone(), paths.clone()).unwrap();
    let agent = row(dir.path());
    engine.put(agent.clone(), None).unwrap();
    let throttle = |enabled| Action::SetMemoryHigh {
        agent: agent.id.clone(),
        bytes: if enabled { Some(MB) } else { None },
    };
    engine
        .start_pressure(
            &agent.id,
            vec![Action::FreezeChildren(agent.id.clone()), throttle(true)],
        )
        .unwrap();
    engine.await_work();
    assert_eq!(
        engine.get(&agent.id).unwrap().reason.as_deref(),
        Some("memory_high,cpu_freeze")
    );
    engine
        .start_pressure(&agent.id, vec![throttle(false)])
        .unwrap();
    engine.await_work();
    let still_frozen = engine.get(&agent.id).unwrap();
    assert_eq!(still_frozen.state, AgentState::Throttled);
    assert_eq!(still_frozen.reason.as_deref(), Some("cpu_freeze"));

    backend.0.lock().unwrap().owned = false;
    engine.tick().unwrap();
    engine.await_work();
    assert_eq!(engine.get(&agent.id).unwrap().state, AgentState::Error);
    drop(engine);
    backend.0.lock().unwrap().owned = true;
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    engine.await_work();
    assert_eq!(engine.get(&agent.id).unwrap().state, AgentState::Throttled);

    engine
        .start_pressure(
            &agent.id,
            vec![throttle(true), Action::ThawChildren(agent.id.clone())],
        )
        .unwrap();
    engine.await_work();
    let still_throttled = engine.get(&agent.id).unwrap();
    assert_eq!(still_throttled.state, AgentState::Throttled);
    assert_eq!(still_throttled.reason.as_deref(), Some("memory_high"));
    engine
        .start_pressure(&agent.id, vec![throttle(false)])
        .unwrap();
    engine.await_work();
    assert_eq!(engine.get(&agent.id).unwrap().state, AgentState::Running);
    assert!(engine
        .change(
            engine.get(&agent.id).unwrap(),
            AgentState::Queued,
            "invalid",
            None
        )
        .is_err());
}

#[test]
fn gate_ignores_a_stopped_agents_worktree() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    let mut engine = Engine::new(FakePlatform::default(), paths).unwrap();
    let mut agent = row(dir.path());
    agent.ownership = None;
    agent.state = AgentState::Done;
    engine.put(agent, None).unwrap();
    let reply = call_rpc(
        &mut engine,
        1,
        "gate.acquire",
        json!({"class":"build","argv":["cargo", "test"],"cwd":dir.path()}),
    )
    .unwrap();
    assert!(matches!(reply, Reply::Value(value) if value["status"] == "granted"));
    assert!(engine.tickets[&1].agent.is_none());
}

#[test]
fn duplicate_run_request_returns_the_same_agent_after_restart() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[gate.build]\nmatch=[]\n").unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    assert!(Command::new("git")
        .arg("init")
        .arg("-q")
        .arg(&repo)
        .status()
        .unwrap()
        .success());
    let backend = FakePlatform::default();
    let mut engine = Engine::new(backend.clone(), paths.clone()).unwrap();
    let params =
        json!({"agent":"codex","repo":repo,"request_id":"251c09a1-e115-4e19-969b-cece4da4c16b"});
    let (first_reply, first) = mpsc::channel();
    let (duplicate_reply, duplicate) = mpsc::channel();
    engine.dispatch(1, "run", params.clone(), first_reply);
    engine.dispatch(2, "run", params.clone(), duplicate_reply);
    engine.await_work();
    let Reply::Value(first) = first.try_recv().unwrap().unwrap() else {
        panic!("expected an agent view");
    };
    let Reply::Value(duplicate) = duplicate.try_recv().unwrap().unwrap() else {
        panic!("expected an agent view");
    };
    assert_eq!(duplicate["id"], first["id"]);
    assert_eq!(backend.0.lock().unwrap().started, 1);
    drop(engine);

    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    let repeated = call(&mut engine, 3, "run", params);
    assert_eq!(repeated["id"], first["id"]);
    assert_eq!(engine.store.agents().unwrap().len(), 1);
    assert_eq!(backend.0.lock().unwrap().started, 1);
    engine.await_work();
}

#[test]
fn repeated_restore_request_reuses_the_saved_checkpoint_after_restart() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    let backend = FakePlatform::default();
    let mut engine = Engine::new(backend.clone(), paths.clone()).unwrap();
    let mut agent = row(dir.path());
    agent.ownership = None;
    agent.state = AgentState::Done;
    engine.put(agent.clone(), None).unwrap();
    engine.store.snapshot(&agent.id, 1, &timestamp()).unwrap();
    let params = json!({"id":agent.id, "cp":1, "request_id":"restore-fixture"});
    assert_eq!(
        call(&mut engine, 1, "restore", params.clone()),
        json!({"saved":2})
    );
    drop(engine);

    backend.0.lock().unwrap().fail_restore = true;
    let mut engine = Engine::new(backend, paths).unwrap();
    assert_eq!(call(&mut engine, 2, "restore", params), json!({"saved":2}));
}

#[test]
fn restart_finishes_a_restore_whose_worker_applied_it_before_receipt_commit() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    let backend = FakePlatform::default();
    backend.0.lock().unwrap().preserved_restore_paths = vec![PathBuf::from("late-edit")];
    let mut engine = Engine::new(backend.clone(), paths.clone()).unwrap();
    let mut agent = row(dir.path());
    agent.ownership = None;
    agent.state = AgentState::Done;
    engine.put(agent.clone(), None).unwrap();
    engine.store.snapshot(&agent.id, 1, &timestamp()).unwrap();

    let request_id = "restore-interrupted";
    // Run exactly the worker's portion and drop the scheduler before it can
    // commit the state event and RPC result.
    backend
        .restore(
            dir.path(),
            &agent.id,
            1,
            &[],
            &engine.store.checkpoint_registration(&agent.id),
            |update| {
                engine
                    .store
                    .journal_restore(&agent.id, Some(request_id), 1, update)
            },
        )
        .unwrap();
    assert!(engine.store.events(0).unwrap().is_empty());
    assert!(engine.store.pending_restore(&agent.id).unwrap().is_some());
    drop(engine);

    let mut engine = Engine::new(backend.clone(), paths.clone()).unwrap();
    let params = json!({"id":agent.id, "cp":1, "request_id":request_id});
    for _ in 0..2 {
        assert_eq!(
            call(&mut engine, 1, "restore", params.clone()),
            json!({"saved":2,"preserved":["late-edit"]})
        );
    }
    assert!(request(
        &mut engine,
        "restore",
        json!({"id":agent.id, "cp":2, "request_id":request_id})
    )
    .is_err());
    assert_eq!(backend.0.lock().unwrap().restores, 1);
    assert!(engine.store.pending_restore(&agent.id).unwrap().is_none());
    assert!(!engine.store.has_snapshot(&agent.id, 3).unwrap());
    let events = engine.store.events(0).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].1.reason.as_deref(), Some("checkpoint_restored"));
    assert!(events[0]
        .1
        .diagnostic
        .as_deref()
        .unwrap()
        .contains("late-edit"));
}

#[test]
fn repeated_resume_request_does_not_relaunch_an_agent_stopped_since_the_request() {
    let dir = TempDir::new().unwrap();
    let (mut engine, backend, id, release) = blocked_launch(&dir);
    let request_id = "resume-fixture".to_owned();
    assert_eq!(
        engine.resume(&id, Some(request_id.clone())).unwrap().state,
        AgentState::Starting
    );
    assert!(engine
        .store
        .agent(&id)
        .unwrap()
        .resume_requests
        .contains(&request_id));
    release.send(()).unwrap();
    engine.await_work();
    assert_eq!(state_reply(&mut engine, "stop", &id), AgentState::Done);
    assert_eq!(
        engine.resume(&id, Some(request_id)).unwrap().state,
        AgentState::Done
    );
    assert_eq!(backend.0.lock().unwrap().started, 1);
}

#[test]
fn restore_failure_keeps_autosnapshot_in_sqlite() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    let backend = FakePlatform::default();
    backend.0.lock().unwrap().fail_restore = true;
    let mut engine = Engine::new(backend.clone(), paths.clone()).unwrap();
    let mut agent = row(dir.path());
    agent.ownership = None;
    agent.state = AgentState::Done;
    engine.put(agent.clone(), None).unwrap();
    engine.store.snapshot(&agent.id, 1, &timestamp()).unwrap();

    let params = json!({"id": agent.id, "cp": 1, "request_id": "before-journal"});
    assert!(request(&mut engine, "restore", params.clone()).is_err());
    drop(engine);
    let reopened = Store::open(&paths.state.join("vivarium.sqlite3")).unwrap();
    assert!(reopened.has_snapshot(&agent.id, 2).unwrap());
    assert!(reopened.events(0).unwrap().is_empty());
    drop(reopened);

    backend.0.lock().unwrap().fail_restore = false;
    let mut engine = Engine::new(backend, paths).unwrap();
    assert_eq!(call(&mut engine, 1, "restore", params), json!({"saved": 2}));
    assert!(!engine.store.has_snapshot(&agent.id, 3).unwrap());
}

#[test]
fn restore_recovery_retries_after_index_lock_clears_and_hides_the_lock_path() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    let backend = FakePlatform::default();
    let mut engine = Engine::new(backend.clone(), paths.clone()).unwrap();
    let mut agent = row(dir.path());
    agent.ownership = None;
    agent.state = AgentState::Done;
    engine.put(agent.clone(), None).unwrap();
    engine
        .store
        .prepare_restore(
            &agent.id,
            Some("locked"),
            1,
            &RestorePlan {
                saved: 2,
                before: "before".into(),
                after: "after".into(),
                after_index: None,
                checkout_ready: None,
            },
        )
        .unwrap();
    {
        let mut state = backend.0.lock().unwrap();
        state.restores = 1;
        state.restore_index_locked = true;
    }
    drop(engine);

    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    assert_eq!(backend.0.lock().unwrap().restore_recovery_attempts, 1);
    let params = json!({"id": agent.id, "cp": 1, "request_id": "locked"});
    let Err(err) = request(&mut engine, "restore", params.clone()) else {
        panic!("expected a restore error");
    };
    assert_eq!(err.message, "failed to restore the checkpoint");
    assert!(engine.store.pending_restore(&agent.id).unwrap().is_some());
    assert!(engine.store.events(0).unwrap().is_empty());

    let retry = engine.restore_retries[&agent.id];
    engine.tick_at(retry - Duration::from_millis(1)).unwrap();
    engine.await_work();
    assert_eq!(backend.0.lock().unwrap().restore_recovery_attempts, 2);
    backend.0.lock().unwrap().restore_index_locked = false;
    engine.tick_at(retry).unwrap();
    engine.await_work();
    assert_eq!(backend.0.lock().unwrap().restore_recovery_attempts, 3);
    assert_eq!(call(&mut engine, 1, "restore", params), json!({"saved": 2}));
    assert!(engine.store.pending_restore(&agent.id).unwrap().is_none());
}

pub(super) fn blocked_launch(
    dir: &TempDir,
) -> (
    Engine<FakePlatform>,
    FakePlatform,
    AgentId,
    mpsc::Sender<()>,
) {
    let paths = paths(dir);
    paths.prepare().unwrap();
    std::fs::write(
        &paths.config,
        "[admission]\nmax_agents=1\n[gate.build]\nmatch=[]\n",
    )
    .unwrap();
    let (started, entered) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    let backend = FakePlatform::default();
    {
        let mut state = backend.0.lock().unwrap();
        state.database = Some(paths.state.join("vivarium.sqlite3"));
        state.block_launch = Some((started, blocked));
    }
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    let mut agent = row(dir.path());
    agent.ownership = None;
    agent.state = AgentState::Queued;
    engine.put(agent.clone(), None).unwrap();
    engine.enqueue(&agent).unwrap();
    entered.recv_timeout(Duration::from_secs(2)).unwrap();
    (engine, backend, agent.id, release)
}

#[test]
fn pressure_ticks_continue_while_launch_is_blocked() {
    let dir = TempDir::new().unwrap();
    let (mut engine, backend, id, release) = blocked_launch(&dir);
    assert_eq!(engine.get(&id).unwrap().state, AgentState::Starting);
    let mut next = Duration::ZERO;
    for seconds in 0..=3 {
        // Advance the scheduler's monotonic clock while the backend is held
        // after releasing the workload. The launch cannot complete in this loop.
        let now = Duration::from_secs(seconds);
        engine.scheduler_step(&mut next, now);
        engine.scheduler_step(&mut next, now + Duration::from_millis(500));
    }
    assert_eq!(backend.0.lock().unwrap().pressure_ticks, 4);
    backend.0.lock().unwrap().pressure_full = true;
    engine.scheduler_step(&mut next, Duration::from_secs(4));
    let Reply::Value(agents) = engine.handle(0, "ls", json!({})).unwrap() else {
        panic!("expected agent listing while launch blocked");
    };
    assert_eq!(agents[0]["state"], "Starting");
    assert_eq!(agents[0]["pressure"], "memory");
    release.send(()).unwrap();
    engine.await_work();
    assert_eq!(engine.get(&id).unwrap().state, AgentState::Running);
}

#[test]
fn stop_cancels_starting_and_terminates_work_already_released() {
    let dir = TempDir::new().unwrap();
    let (mut engine, backend, id, release) = blocked_launch(&dir);
    let (reply, response) = mpsc::channel();
    engine.dispatch(0, "stop", json!({"id": id}), reply);
    assert!(response.try_recv().is_err());
    let persisted = engine.store.agent(&id).unwrap();
    assert_eq!(persisted.state, AgentState::Starting);
    assert!(persisted.stop_intent.is_some());
    assert_eq!(
        engine.resume(&id, None).unwrap().state,
        AgentState::Starting
    );
    let mut waiting = row(dir.path());
    waiting.id = AgentId("waiting".into());
    waiting.ownership = None;
    waiting.state = AgentState::Queued;
    engine.put(waiting.clone(), None).unwrap();
    engine.enqueue(&waiting).unwrap();
    assert_eq!(engine.admission.queue_position(&waiting.id), Some(1));
    release.send(()).unwrap();
    engine.await_work();
    let Reply::Value(value) = response.try_recv().unwrap().unwrap() else {
        panic!("expected stop response");
    };
    assert_eq!(value["state"], "Done");
    assert!(engine.store.agent(&id).unwrap().ownership.is_none());
    let state = backend.0.lock().unwrap();
    assert_eq!(state.started, 1);
    assert_eq!(state.terminated, 1);
}

#[test]
fn restart_reverifies_durable_starting_record_without_launching_again() {
    let dir = TempDir::new().unwrap();
    let (engine, backend, id, release) = blocked_launch(&dir);
    let paths = engine.paths.clone();
    assert_eq!(engine.store.agent(&id).unwrap().state, AgentState::Starting);
    drop(engine);
    let mut recovered = Engine::new(backend.clone(), paths).unwrap();
    recovered.await_work();
    release.send(()).unwrap();
    assert_eq!(recovered.get(&id).unwrap().state, AgentState::Running);
    assert_eq!(backend.0.lock().unwrap().started, 1);
    assert!(backend.0.lock().unwrap().verified > 0);
    assert_eq!(state_reply(&mut recovered, "stop", &id), AgentState::Done);
}

#[test]
fn failed_thaw_retries_and_out_of_band_freeze_is_reconciled() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    let backend = FakePlatform::default();
    backend.0.lock().unwrap().owned = true;
    let agent = row(dir.path());
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    engine.put(agent.clone(), None).unwrap();
    engine.start_monitor(agent.clone()).unwrap();
    engine.await_work();
    let tick = |engine: &mut Engine<FakePlatform>, seconds| {
        engine.start = Instant::now() - Duration::from_secs(seconds);
        engine.tick().unwrap();
        engine.await_work();
    };

    backend.0.lock().unwrap().cpu_critical = true;
    tick(&mut engine, 1);
    assert!(backend.0.lock().unwrap().frozen);
    {
        let mut state = backend.0.lock().unwrap();
        state.cpu_critical = false;
        state.fail_thaw = true;
    }
    tick(&mut engine, 2);
    tick(&mut engine, 33);
    assert_eq!(engine.get(&agent.id).unwrap().state, AgentState::Throttled);
    assert!(engine.store.events(0).unwrap().iter().any(|(_, event)| {
        event.kind == "enforcement_failed"
            && event.reason.as_deref() == Some("thaw_children: fixture could not thaw")
    }));
    backend.0.lock().unwrap().fail_thaw = false;
    tick(&mut engine, 35);
    assert!(!backend.0.lock().unwrap().frozen);
    assert_eq!(engine.get(&agent.id).unwrap().state, AgentState::Running);

    backend.0.lock().unwrap().frozen = true;
    tick(&mut engine, 36); // observe drift
    tick(&mut engine, 37); // reconcile it
    assert!(!backend.0.lock().unwrap().frozen);
    assert_eq!(engine.get(&agent.id).unwrap().state, AgentState::Running);
}

#[test]
fn repeated_memory_high_failures_coalesce_and_escalate() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[pressure.memory]\nthrottle_max_s=60\n").unwrap();
    let backend = FakePlatform::default();
    {
        let mut state = backend.0.lock().unwrap();
        state.owned = true;
        state.memory_errno = Some(libc::EBUSY);
        state.available = Some(1000 * MB);
    }
    let agent = row(dir.path());
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    engine.put(agent.clone(), None).unwrap();
    engine.start_monitor(agent.clone()).unwrap();
    engine.await_work();
    for tick in [1, 3, 6, 8, 9] {
        let now = Duration::from_secs(tick);
        engine.start = Instant::now() - now;
        engine.tick_at(now).unwrap();
        engine.await_work();
    }
    assert_eq!(backend.0.lock().unwrap().memory_writes, 3);
    assert_eq!(engine.get(&agent.id).unwrap().state, AgentState::Evicted);
    let failures: Vec<_> = engine
        .store
        .events(0)
        .unwrap()
        .into_iter()
        .filter(|(_, event)| event.kind == "enforcement_failed")
        .collect();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].1.count, Some(3));
    assert_eq!(failures[0].1.errno, Some(libc::EBUSY));
}

#[test]
fn missing_cgroup_drops_controls_and_permission_failure_degrades_doctor() {
    for (errno, degraded) in [
        (libc::ENOENT, false),
        (libc::EACCES, true),
        (libc::EPERM, true),
    ] {
        let dir = TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        let backend = FakePlatform::default();
        {
            let mut state = backend.0.lock().unwrap();
            state.owned = true;
            state.memory_errno = Some(errno);
            state.available = Some(1000 * MB);
        }
        let agent = row(dir.path());
        let mut engine = Engine::new(backend.clone(), paths).unwrap();
        engine.put(agent.clone(), None).unwrap();
        engine.start_monitor(agent.clone()).unwrap();
        engine.await_work();
        for tick in [1, 2] {
            engine.start = Instant::now() - Duration::from_secs(tick);
            engine.tick().unwrap();
            engine.await_work();
        }
        assert_eq!(backend.0.lock().unwrap().memory_writes, 1);
        let Reply::Value(status) = engine.handle(0, "doctor", json!({})).unwrap() else {
            panic!("expected doctor status");
        };
        assert_eq!(
            status["degraded_agents"],
            if degraded {
                json!([agent.id])
            } else {
                json!([])
            }
        );
        let failures: Vec<_> = engine
            .store
            .events(0)
            .unwrap()
            .into_iter()
            .filter(|(_, event)| event.kind == "enforcement_failed")
            .collect();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].1.errno, Some(errno));
    }
}

#[test]
fn capped_launch_disables_swap_only_when_delegated_with_swap() {
    for (process_group, swap, expected) in [
        (false, true, Some(0)),
        (false, false, None),
        (true, true, None),
    ] {
        let dir = TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        std::fs::write(&paths.config, "[gate.build]\nmatch=[]\n").unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        assert!(Command::new("git")
            .arg("init")
            .arg("-q")
            .arg(&repo)
            .status()
            .unwrap()
            .success());
        let backend = FakePlatform::default();
        {
            let mut state = backend.0.lock().unwrap();
            state.process_group = process_group;
            state.swap = swap;
        }
        let mut engine = Engine::new(backend.clone(), paths).unwrap();
        call(&mut engine, 1, "run", json!({"agent":"codex","repo":repo}));
        engine.await_work();
        let state = backend.0.lock().unwrap();
        assert_eq!(state.launch_limits.len(), 1, "{process_group} {swap}");
        assert_eq!(state.launch_limits[0].memory_swap_max, expected);
        assert!(state.launch_limits[0].memory_max.is_some());
    }
}
fn mock_agent_binary() -> PathBuf {
    // The test binary lives somewhere under the profile dir (deps/ in a
    // plain target dir, build/<crate>/<hash>/ in the shared one); the
    // mock-agent binary built via the dev-dependency sits in the
    // profile dir. Walk ancestors until it shows up.
    let exe = std::env::current_exe().expect("current exe");
    let mut dir = exe.parent().expect("exe dir");
    loop {
        let candidate = dir.join("vivarium-mock-agent");
        if candidate.is_file() {
            return candidate;
        }
        dir = dir.parent().expect("profile dir ancestor");
    }
}

fn mock_session_turns(mock_state: &Path, session_id: &str) -> u64 {
    let text = std::fs::read_to_string(
        mock_state
            .join("sessions")
            .join(format!("{session_id}.json")),
    )
    .unwrap();
    serde_json::from_str::<serde_json::Value>(&text).unwrap()["turn_count"]
        .as_u64()
        .unwrap()
}

fn mock_agent_fixture(
    dir: &TempDir,
    provider: &str,
) -> (Engine<FakePlatform>, FakePlatform, AgentId, PathBuf) {
    let paths = paths(dir);
    paths.prepare().unwrap();
    let binary = mock_agent_binary();
    std::fs::write(
        &paths.config,
        format!(
            "[agents.{provider}]\ncmd = {:?}\n[gate.build]\nmatch=[]\n",
            binary.to_string_lossy()
        ),
    )
    .unwrap();
    let mock_state = dir.path().join("mock-state");
    let backend = FakePlatform::default();
    {
        let mut state = backend.0.lock().unwrap();
        state.exec_argv = true;
        state.mock_state_dir = Some(mock_state.clone());
    }
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    let mut agent = row(dir.path());
    agent.provider = provider.into();
    agent.ownership = None;
    agent.state = AgentState::Queued;
    engine.put(agent.clone(), None).unwrap();
    engine.enqueue(&agent).unwrap();
    engine.await_work();
    assert_eq!(engine.get(&agent.id).unwrap().state, AgentState::Running);
    (engine, backend, agent.id, mock_state)
}

#[test]
fn evicted_mock_agent_resumes_the_caller_provided_session() {
    let dir = TempDir::new().unwrap();
    let binary = mock_agent_binary();
    let binary = binary.to_str().unwrap().to_string();
    let (mut engine, backend, id, mock_state) = mock_agent_fixture(&dir, "mock");

    // First launch: Vivarium generated the id and the adapter's
    // build passed --session-id <id> as argv elements.
    let launched = backend.0.lock().unwrap().launched_argvs.clone();
    assert_eq!(launched.len(), 1);
    assert_eq!(launched[0][0], binary);
    assert_eq!(launched[0][1], "--session-id");
    let session_id = launched[0][2].clone();
    assert!(vivarium_providers::validate_session_id(&session_id).is_ok());
    assert_eq!(mock_session_turns(&mock_state, &session_id), 1);
    let first_seq = engine.get(&id).unwrap().launch.unwrap().seq;
    assert_eq!(
        engine
            .store
            .session_id_for_launch(first_seq)
            .unwrap()
            .as_deref(),
        Some(session_id.as_str())
    );

    std::fs::write(dir.path().join("work.txt"), "v1").unwrap();
    engine.start_eviction(&id).unwrap();
    engine.await_work();
    let evicted = engine.get(&id).unwrap();
    assert_eq!(evicted.state, AgentState::Evicted);
    assert_eq!(
        evicted.pending_restart.unwrap().work_files,
        crate::providers::WorkFileStatus::PreservedByCheckpoint
    );
    assert!(engine.store.has_snapshot(&id, 1).unwrap());

    engine.tick().unwrap();
    engine.await_work();
    {
        let relaunched = backend.0.lock().unwrap();
        assert_eq!(relaunched.started, 2);
        assert_eq!(
            relaunched.launched_argvs[1],
            vec![binary, "--resume".to_string(), session_id.clone()]
        );
    }
    assert_eq!(mock_session_turns(&mock_state, &session_id), 2);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("work.txt")).unwrap(),
        "v1"
    );
    let second = engine.get(&id).unwrap();
    let second_seq = second.launch.unwrap().seq;
    assert_ne!(second_seq, first_seq);
    assert_eq!(second.pending_restart, None);
    assert_eq!(
        engine
            .store
            .session_id_for_launch(second_seq)
            .unwrap()
            .as_deref(),
        Some(session_id.as_str())
    );
    let restart = engine
        .store
        .restart_for_launch(second_seq)
        .unwrap()
        .unwrap();
    assert_eq!(restart.agent, id);
    assert_eq!(restart.kind, vivarium_providers::RestartKind::SessionResume);
    assert_eq!(restart.diagnostic, None);
    assert_eq!(
        restart.work_file_status,
        crate::providers::WorkFileStatus::PreservedByCheckpoint
    );
    assert_eq!(
        restart.resumed_session_id.as_deref(),
        Some(session_id.as_str())
    );
    assert!(engine
        .store
        .restart_for_launch(first_seq)
        .unwrap()
        .is_none());
}

#[test]
fn evicted_agent_with_unsupported_resume_reruns_and_records_the_diagnostic() {
    let dir = TempDir::new().unwrap();
    let binary = mock_agent_binary();
    let binary = binary.to_str().unwrap().to_string();
    let (mut engine, backend, id, mock_state) = mock_agent_fixture(&dir, "custom");

    // Generic adapter: exact v0.1 argv, no session capture.
    let launched = backend.0.lock().unwrap().launched_argvs.clone();
    assert_eq!(launched[0], vec![binary.clone()]);
    let first_seq = engine.get(&id).unwrap().launch.unwrap().seq;
    assert_eq!(engine.store.session_id_for_launch(first_seq).unwrap(), None);

    // Simulate an id captured from the run (a future source): the
    // mock generated its own session file on the first launch.
    let sessions = mock_state.join("sessions");
    let mut files: Vec<_> = std::fs::read_dir(&sessions)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .collect();
    assert_eq!(files.len(), 1);
    let captured_path = files.pop().unwrap();
    let captured_id = captured_path
        .file_stem()
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let preserved_bytes = std::fs::read(&captured_path).unwrap();
    engine
        .store
        .record_session_id(first_seq, &id, &captured_id)
        .unwrap();
    std::fs::write(dir.path().join("work.txt"), "v1").unwrap();

    engine.start_eviction(&id).unwrap();
    engine.await_work();
    assert_eq!(engine.get(&id).unwrap().state, AgentState::Evicted);
    assert!(engine.store.has_snapshot(&id, 1).unwrap());

    engine.tick().unwrap();
    engine.await_work();
    {
        let relaunched = backend.0.lock().unwrap();
        assert_eq!(relaunched.started, 2);
        assert_eq!(relaunched.launched_argvs[1], vec![binary]);
    }
    let second_seq = engine.get(&id).unwrap().launch.unwrap().seq;
    let restart = engine
        .store
        .restart_for_launch(second_seq)
        .unwrap()
        .unwrap();
    assert_eq!(restart.kind, vivarium_providers::RestartKind::ProcessRerun);
    assert_eq!(
        restart.diagnostic,
        Some(vivarium_providers::ResumeUnsupported::NotSupported(
            "generic".into()
        ))
    );
    assert_eq!(
        restart.work_file_status,
        crate::providers::WorkFileStatus::PreservedByCheckpoint
    );
    assert_eq!(restart.resumed_session_id, None);
    assert_eq!(
        engine.store.session_id_for_launch(second_seq).unwrap(),
        None
    );
    // Work files intact: the first run's session file is untouched
    // and the re-run made a fresh mock session instead of resuming.
    assert_eq!(std::fs::read(&captured_path).unwrap(), preserved_bytes);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("work.txt")).unwrap(),
        "v1"
    );
    assert_eq!(std::fs::read_dir(&sessions).unwrap().count(), 2);
}

#[test]
fn exec_prepare_claims_one_reservation_and_reconcile_releases_it() {
    use vivarium_core::runtime_model::ReservationState;

    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[agents.codex]\nmemory_reserve_mb=256\n").unwrap();
    let backend = FakePlatform::default();
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    let mut sleeper = Command::new("sleep").arg("30").spawn().unwrap();
    let params = json!({
        "agent": "codex",
        "worktree": dir.path(),
        "pid": sleeper.id(),
        "program": "/bin/cat",
        "io_mode": "stdio",
        "idempotency_key": "exec-test-key-1",
    });
    let Reply::Value(prepared) = engine.handle(0, "exec.prepare", params.clone()).unwrap() else {
        panic!("exec.prepare must return a value");
    };
    let agent_id = prepared["agent_id"].as_str().unwrap().to_string();
    let reservation_id = prepared["reservation_id"].as_str().unwrap().to_string();
    assert_eq!(reservation_id, format!("exec-{agent_id}"));
    assert_eq!(prepared["unit"], format!("agent-{agent_id}.scope"));
    assert_eq!(prepared["slice"], "vivarium.slice");
    assert_eq!(prepared["reserved_bytes"], 256 * MIB);
    assert_eq!(prepared["generation"], 3); // create(gen1) -> fit(2) -> claim(3)
    assert_eq!(prepared["owner_nonce"].as_str().unwrap().len(), 64);
    assert_eq!(prepared["adapter"], "codex");
    assert_eq!(prepared["placement"], "standalone");
    assert_eq!(prepared["launch"], "in_place_exec");

    let rows = engine.store.reservations().unwrap();
    assert_eq!(rows.len(), 1, "exactly one reservation (A-4)");
    assert_eq!(rows[0].id, reservation_id);
    assert_eq!(rows[0].state, ReservationState::Starting);
    let fields = engine
        .store
        .ownership_fields(&AgentId(agent_id.clone()))
        .unwrap()
        .unwrap();
    assert_eq!(fields.leg, "in_place");
    assert_eq!(fields.launch, "in_place_exec");
    assert_eq!(fields.root_pid, Some(i64::from(sleeper.id())));
    assert_eq!(
        fields.owner_nonce.as_deref(),
        prepared["owner_nonce"].as_str()
    );
    let sample = engine.sample_admission_memory();
    let memory = engine.admission.check_memory(&sample, Some(MB));
    // F4: counted exactly once, in the Admission ledger (not the
    // external map); the budget drops by the full reserve.
    assert!(!memory.external.contains_key(&reservation_id));
    assert_eq!(
        memory.available_for_new_bytes,
        i128::from(5800 * MB) - i128::from(256 * MIB)
    );

    // Idempotent retry claims nothing new and keeps one row.
    let Reply::Value(replayed) = engine.handle(0, "exec.prepare", params).unwrap() else {
        panic!("replay must return a value");
    };
    assert_eq!(replayed["reservation_id"], reservation_id);
    assert_eq!(engine.store.reservations().unwrap().len(), 1);
    assert_eq!(
        engine
            .store
            .reservation(&reservation_id)
            .unwrap()
            .unwrap()
            .generation,
        3
    );

    // Alive workload: reconciliation must not release.
    engine.reconcile_execs();
    assert_eq!(
        engine
            .store
            .reservation(&reservation_id)
            .unwrap()
            .unwrap()
            .state,
        ReservationState::Starting
    );

    // End evidence: release through the frozen machine.
    sleeper.kill().unwrap();
    let _ = sleeper.wait();
    backend.0.lock().unwrap().exec_ended = true;
    engine.reconcile_execs();
    assert_eq!(
        engine
            .store
            .reservation(&reservation_id)
            .unwrap()
            .unwrap()
            .state,
        ReservationState::Released
    );
    let sample = engine.sample_admission_memory();
    let memory = engine.admission.check_memory(&sample, Some(MB));
    assert!(!memory.external.contains_key(&reservation_id));
}

#[test]
fn exec_prepare_refusal_creates_no_reservation() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    let backend = FakePlatform::default();
    backend.0.lock().unwrap().exec_refusal = Some("parent_limit_escape");
    let mut engine = Engine::new(backend, paths).unwrap();
    let params = json!({
        "agent": "codex",
        "worktree": dir.path(),
        "pid": std::process::id(),
        "program": "/bin/cat",
        "io_mode": "tty",
        "idempotency_key": "exec-refused-key",
    });
    let err = engine.handle(0, "exec.prepare", params).unwrap_err();
    assert_eq!(err.code, -32015);
    assert!(err.message.starts_with("parent_limit_escape: "), "{err}");
    assert!(engine.store.reservations().unwrap().is_empty());
}

// --- DaemonSpawn (worker.start/signal/status/attach_client) ---

use std::fs::File as StdFile;
use std::io::Read as _;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt as _;

const FAKE_SUPERVISOR_PY: &str = r#"#!/usr/bin/python3
import fcntl, json, os, signal, socket, subprocess, sys, threading, time
from pathlib import Path
slot = Path(sys.argv[2])
spec = json.loads((slot / "spawn-spec.json").read_text())
def ticks(pid):
    data = Path(f"/proc/{pid}/stat").read_text()
    return int(data.rsplit(") ", 1)[1].split()[19])
boot = Path("/proc/sys/kernel/random/boot_id").read_text().strip()
pid = os.getpid()
cgroup = ""
for line in Path(f"/proc/{pid}/cgroup").read_text().splitlines():
    parts = line.split(":", 2)
    if len(parts) == 3 and parts[2]:
        cgroup = parts[2]
ready = {"pid": pid, "ticks": ticks(pid), "cgroup": cgroup, "boot_id": boot}
(slot / "ready.json").write_text(json.dumps(ready))
is_pty = spec["mode"] == "pty"
if is_pty:
    def serve():
        path = str(slot / "master.sock")
        try:
            os.unlink(path)
        except FileNotFoundError:
            pass
        srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        srv.bind(path)
        srv.listen(4)
        while True:
            try:
                conn, _ = srv.accept()
            except OSError:
                return
            try:
                socket.send_fds(conn, [b"M"], [3])
            except OSError:
                pass
            conn.close()
    threading.Thread(target=serve, daemon=True).start()
deadline = time.time() + 30
go = None
while time.time() < deadline:
    gp = slot / "go.json"
    if gp.exists():
        try:
            go = json.loads(gp.read_text())
            break
        except Exception:
            pass
    time.sleep(0.01)
if go is None:
    sys.exit(3)
def dec(h):
    return bytes.fromhex(h)
argv = [dec(a) for a in spec["argv_hex"]]
env = {}
for k, v in spec["env_hex"]:
    env[dec(k).decode("utf-8", "surrogateescape")] = dec(v).decode("utf-8", "surrogateescape")
env["VIVARIUM_OWNER_NONCE"] = spec["owner_nonce"]
env["VIVARIUM_AGENT_ID"] = spec["agent_id"]
env.setdefault("PATH", "/usr/bin:/bin")
def preexec():
    if is_pty:
        os.setsid()
        import termios
        fcntl.ioctl(0, termios.TIOCSCTTY, 0)
        os.tcsetpgrp(0, os.getpgrp())
child = subprocess.Popen(argv, cwd=spec["cwd"], env=env, preexec_fn=preexec if is_pty else None)
try:
    wt = ticks(child.pid)
except Exception:
    wt = None
(slot / "started.json").write_text(json.dumps({"pid": child.pid, "ticks": wt}))
def forward(signum, frame):
    try:
        os.kill(child.pid, signum)
    except OSError:
        pass
def hangup(signum, frame):
    try:
        os.close(3)
    except OSError:
        pass
    forward(signal.SIGHUP, frame)
for sig in (signal.SIGHUP, signal.SIGTERM, signal.SIGUSR1):
    signal.signal(sig, forward)
if is_pty:
    signal.signal(signal.SIGUSR2, hangup)
    for sig in (signal.SIGINT, signal.SIGQUIT, signal.SIGTSTP, signal.SIGTTIN, signal.SIGTTOU):
        signal.signal(sig, signal.SIG_IGN)
else:
    for sig in (signal.SIGINT, signal.SIGQUIT, signal.SIGUSR2):
        signal.signal(sig, forward)
rc = child.wait()
if rc < 0:
    raw = -rc
    code = None
    sig = -rc
else:
    raw = rc << 8
    code = rc
    sig = None
status = {"generation": spec["generation"], "boot_id": boot, "root_pid": pid, "root_start_ticks": ready["ticks"], "workload_pid": child.pid, "workload_start_ticks": wt, "exit_code": code, "signal": sig, "raw_status": raw, "ended_at": int(time.time())}
(slot / "supervisor-status.json").write_text(json.dumps(status))
(slot / "exited").write_text(str(raw))
"#;

const FAKE_SYSTEMD_RUN: &str = r#"#!/usr/bin/python3
import os, signal, sys
for sig in range(1, 32):
    try:
        signal.signal(sig, signal.SIG_DFL)
    except Exception:
        pass
args = sys.argv[1:]
sep = args.index("--")
opts, cmd = args[:sep], args[sep + 1:]
env = dict(os.environ)
i = 0
while i < len(opts):
    a = opts[i]
    if a.startswith("--setenv="):
        k, v = a[9:].split("=", 1)
        env[k] = v
    elif a == "--unit":
        i += 1
    i += 1
cmd = [c.replace("$$", "$") for c in cmd]
os.execvpe(cmd[0], cmd, env)
"#;

static SPAWN_TEST_LOCK: Mutex<()> = Mutex::new(());

struct PathGuard {
    saved: Option<std::ffi::OsString>,
}

impl PathGuard {
    fn prepend(dir: &Path) -> Self {
        // Isolate PATH to the shim dir + system bins: inheriting the
        // host PATH makes install_shims scan slow drvfs mounts
        // (R3 launch exceeded the 1 s completion budget).
        let saved = std::env::var_os("PATH");
        std::env::set_var("PATH", format!("{}:/usr/bin:/bin", dir.display()));
        Self { saved }
    }
}

impl Drop for PathGuard {
    fn drop(&mut self) {
        match &self.saved {
            Some(value) => std::env::set_var("PATH", value),
            None => std::env::remove_var("PATH"),
        }
    }
}

struct SpawnFixture {
    _dir: TempDir,
    engine: Engine<FakePlatform>,
    backend: FakePlatform,
    _path: PathGuard,
    _lock: std::sync::MutexGuard<'static, ()>,
}

fn hex_of(parts: &[Vec<u8>]) -> Vec<String> {
    parts
        .iter()
        .map(|part| part.iter().map(|b| format!("{b:02x}")).collect())
        .collect()
}

impl SpawnFixture {
    fn new() -> Self {
        let lock = SPAWN_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        std::fs::write(
            &paths.config,
            "[agents.codex]\ncmd=\"cat\"\nmemory_reserve_mb=256\n",
        )
        .unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let shim = bin.join("systemd-run");
        std::fs::write(&shim, FAKE_SYSTEMD_RUN).unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        let supervisor = dir.path().join("fake-supervisor.py");
        std::fs::write(&supervisor, FAKE_SUPERVISOR_PY).unwrap();
        std::fs::set_permissions(&supervisor, std::fs::Permissions::from_mode(0o755)).unwrap();
        let backend = FakePlatform::default();
        backend.0.lock().unwrap().supervisor_program = Some(supervisor);
        let path = PathGuard::prepend(&bin);
        let engine = Engine::new(backend.clone(), paths).unwrap();
        Self {
            _dir: dir,
            engine,
            backend,
            _path: path,
            _lock: lock,
        }
    }

    fn paths(&self) -> Paths {
        paths(&self._dir)
    }

    fn start(
        &mut self,
        client: u64,
        argv: Vec<Vec<u8>>,
        io_mode: &str,
        fds: Vec<OwnedFd>,
        extra: Value,
    ) -> Result<Reply, RpcError> {
        let mut params = json!({
            "agent": "codex",
            "worktree": self._dir.path(),
            "pid": std::process::id(),
            "argv_hex": hex_of(&argv),
            "io_mode": io_mode,
            "idempotency_key": format!("spawn-key-{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or_default()),
            "rows": 24,
            "cols": 80,
        });
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().cloned().unwrap_or_default());
        self.engine
            .handle_with_fds(client, "worker.start", params, fds, None)
    }

    fn status(&mut self, worker_id: &str, lease: &str) -> Result<Value, RpcError> {
        match self.engine.handle(
            0,
            "worker.status",
            json!({"worker_id": worker_id, "lease": lease}),
        )? {
            Reply::Value(value) => Ok(value),
            _ => panic!("unexpected status reply"),
        }
    }

    fn wait_exited(&mut self, worker_id: &str, lease: &str) -> Value {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            self.engine.reconcile_spawns();
            let status = self.status(worker_id, lease).expect("status");
            if status["state"].as_str() == Some("exited") {
                return status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "worker {worker_id} never exited: {status}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn cloexec_pipe() -> (StdFile, StdFile) {
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
    (unsafe { StdFile::from_raw_fd(fds[0]) }, unsafe {
        StdFile::from_raw_fd(fds[1])
    })
}

fn read_exact_deadline(mut file: &StdFile, want: usize, timeout: Duration) -> Vec<u8> {
    let deadline = std::time::Instant::now() + timeout;
    let mut out = Vec::new();
    let mut chunk = [0u8; 16384];
    while out.len() < want {
        assert!(
            std::time::Instant::now() < deadline,
            "read deadline ({want} bytes, got {})",
            out.len()
        );
        let mut pfd = libc::pollfd {
            fd: file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, 100) };
        assert!(rc >= 0);
        if rc == 0 {
            continue;
        }
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => panic!("read: {e}"),
        }
    }
    out
}

fn read_until_deadline(mut file: &StdFile, needle: &str, timeout: Duration) -> String {
    let deadline = std::time::Instant::now() + timeout;
    let mut text = String::new();
    let mut chunk = [0u8; 4096];
    while !text.contains(needle) {
        assert!(
            std::time::Instant::now() < deadline,
            "never saw {needle:?} in {text:?}"
        );
        let mut pfd = libc::pollfd {
            fd: file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, 100) };
        assert!(rc >= 0);
        if rc == 0 {
            continue;
        }
        match file.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => text.push_str(&String::from_utf8_lossy(&chunk[..n]).replace('\r', "")),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => panic!("read: {e}"),
        }
    }
    text
}

#[test]
fn daemon_spawn_stdio_round_trip_and_exit() {
    let mut fx = SpawnFixture::new();
    let (in_read, mut in_write) = cloexec_pipe();
    let (out_read, out_write) = cloexec_pipe();
    let err_write = out_write.try_clone().unwrap();
    let reply = fx
        .start(
            7,
            vec![b"/bin/cat".to_vec()],
            "stdio",
            vec![
                OwnedFd::from(in_read),
                OwnedFd::from(out_write),
                OwnedFd::from(err_write),
            ],
            json!({}),
        )
        .unwrap();
    let Reply::Value(started) = reply else {
        panic!("expected value reply");
    };
    let worker_id = started["worker_id"].as_str().unwrap().to_owned();
    let lease = started["lease_token"].as_str().unwrap().to_owned();
    assert!(worker_id.starts_with("spawn-"), "{worker_id}");
    let agent_id = started["agent_id"].as_str().unwrap().to_owned();
    let fields = fx
        .engine
        .store
        .ownership_fields(&AgentId(agent_id.clone()))
        .unwrap()
        .unwrap();
    assert_eq!(fields.leg, "supervised");
    assert_eq!(fields.launch, "daemon_spawn");
    assert_eq!(
        fields.root_pid.map(|p| p as u64),
        started["supervisor_pid"].as_u64()
    );

    let payload = b"hello\x00binary\xffspawn";
    in_write.write_all(payload).unwrap();
    let got = read_exact_deadline(&out_read, payload.len(), Duration::from_secs(10));
    assert_eq!(got, payload);
    drop(in_write);
    let status = fx.wait_exited(&worker_id, &lease);
    assert_eq!(status["exit_code"], json!(0));
    assert_eq!(status["signal"], Value::Null);
    let rows = fx.engine.store.reservations().unwrap();
    assert_eq!(rows.len(), 1, "exactly one reservation (A-4)");
    // Wrong lease refused on status and signal.
    let err = fx.engine.handle(
        0,
        "worker.status",
        json!({"worker_id": worker_id, "lease": "deadbeef"}),
    );
    assert_eq!(err.unwrap_err().code, -32011);
}

#[test]
fn daemon_spawn_client_loss_term_then_kill() {
    let mut fx = SpawnFixture::new();
    let marker = fx._dir.path().join("term-marker");
    let script = fx._dir.path().join("ignore-term.py");
    std::fs::write(
        &script,
        "import signal, sys, time\n\
         marker = sys.argv[1]\n\
         def on_term(signum, frame):\n    open(marker, 'a').write('term\\n')\n\
         signal.signal(signal.SIGTERM, on_term)\n\
         open(marker + '.ready', 'w').write('ready')\n\
         while True:\n    time.sleep(0.05)\n",
    )
    .unwrap();
    let (in_read, _in_write) = cloexec_pipe();
    let (out_read, out_write) = cloexec_pipe();
    let err_write = out_write.try_clone().unwrap();
    let reply = fx
        .start(
            7,
            vec![
                b"/usr/bin/python3".to_vec(),
                b"-I".to_vec(),
                script.as_os_str().as_encoded_bytes().to_vec(),
                marker.as_os_str().as_encoded_bytes().to_vec(),
            ],
            "stdio",
            vec![
                OwnedFd::from(in_read),
                OwnedFd::from(out_write),
                OwnedFd::from(err_write),
            ],
            json!({}),
        )
        .unwrap();
    let Reply::Value(started) = reply else {
        panic!("expected value reply");
    };
    let worker_id = started["worker_id"].as_str().unwrap().to_owned();
    let lease = started["lease_token"].as_str().unwrap().to_owned();
    let _ = out_read;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !marker.with_extension("ready").exists()
        && !std::path::Path::new(&format!("{}.ready", marker.display())).exists()
    {
        assert!(std::time::Instant::now() < deadline, "workload never ready");
        std::thread::sleep(Duration::from_millis(25));
    }
    // Client loss: SIGTERM first (workload records it, stays alive).
    fx.engine.spawn_detached(7);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if marker.exists() {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "TERM never delivered");
        std::thread::sleep(Duration::from_millis(25));
    }
    let status = fx.status(&worker_id, &lease).unwrap();
    assert_eq!(
        status["state"],
        json!("running"),
        "TERM-ignoring workload must survive grace: {status}"
    );
    // Grace expiry -> kill phase.
    if let Some(worker) = fx.engine.spawns.get_mut(&worker_id) {
        worker.term_at = Some(std::time::Instant::now() - Duration::from_secs(10));
    }
    fx.engine.reconcile_spawns();
    let status = fx.wait_exited(&worker_id, &lease);
    assert_eq!(status["state"], json!("exited"));
    assert!(
        marker.exists(),
        "TERM marker proves SIGTERM preceded the kill"
    );
}

#[test]
fn daemon_spawn_restart_delivers_exit_and_lease_checks() {
    let mut fx = SpawnFixture::new();
    let (in_read, _in_write) = cloexec_pipe();
    let (_out_read, out_write) = cloexec_pipe();
    let err_write = out_write.try_clone().unwrap();
    let reply = fx
        .start(
            7,
            vec![
                b"/bin/sh".to_vec(),
                b"-c".to_vec(),
                b"sleep 0.3; exit 7".to_vec(),
            ],
            "stdio",
            vec![
                OwnedFd::from(in_read),
                OwnedFd::from(out_write),
                OwnedFd::from(err_write),
            ],
            json!({}),
        )
        .unwrap();
    let Reply::Value(started) = reply else {
        panic!("expected value reply");
    };
    let worker_id = started["worker_id"].as_str().unwrap().to_owned();
    let lease = started["lease_token"].as_str().unwrap().to_owned();
    let agent_id = started["agent_id"].as_str().unwrap().to_owned();
    let slot = fx._dir.path().join("runtime").join("spawn").join(&agent_id);
    // Simulated daemon restart: drop engine1, supervisor survives.
    let backend = fx.backend.clone();
    let dir_paths = fx.paths();
    drop(fx.engine);
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while !slot.join("supervisor-status.json").exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "supervisor never finished"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    std::thread::sleep(Duration::from_millis(200));
    let mut engine2 = Engine::new(backend, dir_paths).unwrap();
    engine2.reconcile_spawns();
    let Reply::Value(status) = engine2
        .handle(
            0,
            "worker.status",
            json!({"worker_id": worker_id, "lease": lease}),
        )
        .unwrap()
    else {
        panic!("expected value reply");
    };
    assert_eq!(status["state"], json!("exited"), "{status}");
    assert_eq!(status["exit_code"], json!(7), "{status}");
    // Wrong lease refused on attach; right lease attaches.
    let err = engine2.handle_with_fds(
        9,
        "worker.attach_client",
        json!({"worker_id": worker_id, "lease": "deadbeef"}),
        Vec::new(),
        None,
    );
    assert_eq!(err.unwrap_err().code, -32011);
    let attached = engine2
        .handle_with_fds(
            9,
            "worker.attach_client",
            json!({"worker_id": worker_id, "lease": lease}),
            Vec::new(),
            None,
        )
        .unwrap();
    assert!(matches!(attached, Reply::Value(_)));
}

const TTY_ECHO_PY: &str = r#"import os, shutil, signal, sys
print(f"isatty={os.isatty(0)},{os.isatty(1)},{os.isatty(2)}", flush=True)
print(f"ttyname={os.ttyname(0)}", flush=True)
def report():
    size = shutil.get_terminal_size()
    print(f"size={size.columns}x{size.lines}", flush=True)
report()
def on_winch(signum, frame):
    report()
signal.signal(signal.SIGWINCH, on_winch)
signal.signal(signal.SIGINT, signal.SIG_DFL)
print("ready", flush=True)
while True:
    try:
        line = sys.stdin.buffer.readline()
    except OSError:
        break
    if not line:
        break
    sys.stdout.buffer.write(b"echo:" + line)
    sys.stdout.buffer.flush()
"#;

#[test]
fn daemon_spawn_pty_master_winch_ctrl_c() {
    let mut fx = SpawnFixture::new();
    let script = fx._dir.path().join("tty-echo.py");
    std::fs::write(&script, TTY_ECHO_PY).unwrap();
    let reply = fx
        .start(
            7,
            vec![
                b"/usr/bin/python3".to_vec(),
                b"-I".to_vec(),
                script.as_os_str().as_encoded_bytes().to_vec(),
            ],
            "pty",
            Vec::new(),
            json!({"pty_hold_s": 1}),
        )
        .unwrap();
    let (started, master_fds) = match reply {
        Reply::ValueWithFds(value, fds) => (value, fds),
        _ => panic!("expected pty master fd reply"),
    };
    let worker_id = started["worker_id"].as_str().unwrap().to_owned();
    let lease = started["lease_token"].as_str().unwrap().to_owned();
    let master = StdFile::from(master_fds.into_iter().next().unwrap());
    let text = read_until_deadline(&master, "ready", Duration::from_secs(10));
    assert!(text.contains("isatty=True,True,True"), "{text}");
    assert!(text.contains("ttyname=/dev/pts/"), "{text}");
    assert!(text.contains("size=80x24"), "{text}");
    vivarium_sys::spawn::set_window_size(master.as_raw_fd(), 40, 132).unwrap();
    let text = read_until_deadline(&master, "size=132x40", Duration::from_secs(5));
    assert!(text.contains("size=132x40"), "{text}");
    let mut writer = master.try_clone().unwrap();
    writer.write_all(b"hello\n").unwrap();
    let text = read_until_deadline(&master, "echo:hello", Duration::from_secs(5));
    assert!(text.contains("echo:hello"), "{text}");
    writer.write_all(b"\x03").unwrap();
    let status = fx.wait_exited(&worker_id, &lease);
    assert_eq!(status["signal"], json!(2), "{status}");
}

#[test]
fn daemon_spawn_pty_hold_expiry_hangup() {
    let mut fx = SpawnFixture::new();
    let script = fx._dir.path().join("tty-echo.py");
    std::fs::write(&script, TTY_ECHO_PY).unwrap();
    let reply = fx
        .start(
            7,
            vec![
                b"/usr/bin/python3".to_vec(),
                b"-I".to_vec(),
                script.as_os_str().as_encoded_bytes().to_vec(),
            ],
            "pty",
            Vec::new(),
            json!({"pty_hold_s": 1}),
        )
        .unwrap();
    let (started, master_fds) = match reply {
        Reply::ValueWithFds(value, fds) => (value, fds),
        _ => panic!("expected pty master fd reply"),
    };
    let worker_id = started["worker_id"].as_str().unwrap().to_owned();
    let lease = started["lease_token"].as_str().unwrap().to_owned();
    drop(master_fds);
    let _ = fx.status(&worker_id, &lease).unwrap();
    fx.engine.spawn_detached(7);
    fx.engine.reconcile_spawns();
    let status = fx.status(&worker_id, &lease).unwrap();
    assert_eq!(
        status["state"],
        json!("running"),
        "hold window must keep the workload: {status}"
    );
    if let Some(worker) = fx.engine.spawns.get_mut(&worker_id) {
        worker.detached_at = Some(std::time::Instant::now() - Duration::from_secs(5));
    }
    fx.engine.reconcile_spawns();
    let status = fx.wait_exited(&worker_id, &lease);
    assert_eq!(status["state"], json!("exited"), "{status}");
}

#[test]
fn daemon_spawn_slow_consumer_does_not_block_daemon() {
    let mut fx = SpawnFixture::new();
    let (in_read, mut in_write) = cloexec_pipe();
    let (out_read, out_write) = cloexec_pipe();
    let err_write = out_write.try_clone().unwrap();
    let reply = fx
        .start(
            7,
            vec![b"/bin/cat".to_vec()],
            "stdio",
            vec![
                OwnedFd::from(in_read),
                OwnedFd::from(out_write),
                OwnedFd::from(err_write),
            ],
            json!({}),
        )
        .unwrap();
    let Reply::Value(started) = reply else {
        panic!("expected value reply");
    };
    let worker_id = started["worker_id"].as_str().unwrap().to_owned();
    let lease = started["lease_token"].as_str().unwrap().to_owned();
    let total = 8 * 1024 * 1024usize;
    let writer = thread::spawn(move || {
        let chunk = vec![0x5au8; 65536];
        let mut written = 0usize;
        while written < total {
            if in_write.write_all(&chunk).is_err() {
                break;
            }
            written += chunk.len();
        }
        drop(in_write);
        written
    });
    std::thread::sleep(Duration::from_millis(400));
    let began = std::time::Instant::now();
    let status = fx.status(&worker_id, &lease).unwrap();
    assert!(
        began.elapsed() < Duration::from_secs(2),
        "status blocked behind slow consumer"
    );
    assert_eq!(status["state"], json!("running"));
    let got = read_exact_deadline(&out_read, total, Duration::from_secs(15));
    assert_eq!(got.len(), total);
    assert_eq!(writer.join().unwrap(), total);
    let status = fx.wait_exited(&worker_id, &lease);
    assert_eq!(status["exit_code"], json!(0));
}

#[test]
fn daemon_spawn_queues_until_capacity_frees_then_spawns_once() {
    // PM F8 regression: with capacity that does not fit, a
    // DaemonSpawn queues on the shared Admission queue and does
    // NOT spawn; once capacity frees, it spawns exactly once.
    // (Fails before the queue wiring: worker.start either refused
    // outright or spawned unconditionally.)
    let mut fx = SpawnFixture::new();
    // Starve admission: host available far below headroom+reserve.
    fx.backend.0.lock().unwrap().available = Some(300 * MIB);
    let (in_read, mut in_write) = cloexec_pipe();
    let (out_read, out_write) = cloexec_pipe();
    let err_write = out_write.try_clone().unwrap();
    let fds = vec![
        OwnedFd::from(in_read),
        OwnedFd::from(out_write),
        OwnedFd::from(err_write),
    ];
    let started_reply = fx
        .start(7, vec![b"/bin/cat".to_vec()], "stdio", fds, json!({}))
        .unwrap();
    let Reply::Value(started) = started_reply else {
        panic!("worker.start must return a value");
    };
    let worker_id = started["worker_id"].as_str().unwrap().to_owned();
    let lease = started["lease_token"].as_str().unwrap().to_owned();
    assert_eq!(
        started["state"],
        json!("queued"),
        "must queue, got {started}"
    );
    let worker = fx
        .engine
        .spawns
        .get(&worker_id)
        .expect("queued worker tracked");
    assert!(
        worker.pending.is_some(),
        "spawn must be pending, not launched"
    );
    assert_eq!(
        worker.supervisor_pid, 0,
        "no supervisor may exist while queued"
    );
    assert!(
        !worker.slot_dir.join("ready.json").exists(),
        "no supervisor may start before admission"
    );
    let rows = fx.engine.store.reservations().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].state,
        vivarium_core::runtime_model::ReservationState::Queued,
        "persisted reservation stays Queued until admission"
    );

    // Capacity frees up: tick promotion spawns exactly once.
    fx.backend.0.lock().unwrap().available = Some(7000 * MIB);
    fx.engine.reconcile_spawns();
    let worker = fx
        .engine
        .spawns
        .get(&worker_id)
        .expect("worker still tracked");
    assert!(
        worker.pending.is_none(),
        "admitted spawn must leave the queue"
    );
    assert_ne!(
        worker.supervisor_pid, 0,
        "supervisor must exist after admission"
    );
    assert_eq!(fx.engine.spawns.len(), 1, "exactly one spawn");
    assert_eq!(fx.engine.store.reservations().unwrap().len(), 1);
    let status = fx.status(&worker_id, &lease).unwrap();
    assert_eq!(status["state"], json!("running"), "{status}");

    // The queued launch works end-to-end (fds held across the wait).
    in_write.write_all(b"after-queue").unwrap();
    let got = read_exact_deadline(&out_read, b"after-queue".len(), Duration::from_secs(10));
    assert_eq!(got, b"after-queue");
    drop(in_write);
    let status = fx.wait_exited(&worker_id, &lease);
    assert_eq!(status["exit_code"], json!(0));
}

struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total: u64,
}

const K256: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buffer: [0; 64],
            buffer_len: 0,
            total: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(block[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h) = (
            state[0], state[1], state[2], state[3], state[4], state[5], state[6], state[7],
        );
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K256[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(value);
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total = self.total.wrapping_add(data.len() as u64);
        if self.buffer_len > 0 {
            let take = (64 - self.buffer_len).min(data.len());
            self.buffer[self.buffer_len..self.buffer_len + take].copy_from_slice(&data[..take]);
            self.buffer_len += take;
            data = &data[take..];
            if self.buffer_len == 64 {
                let block = self.buffer;
                Self::compress(&mut self.state, &block);
                self.buffer_len = 0;
            }
        }
        while data.len() >= 64 {
            let (block, rest) = data.split_at(64);
            Self::compress(&mut self.state, block.try_into().unwrap());
            data = rest;
        }
        if !data.is_empty() {
            self.buffer[..data.len()].copy_from_slice(data);
            self.buffer_len = data.len();
        }
    }

    fn finish(mut self) -> [u8; 32] {
        let bit_len = self.total.wrapping_mul(8);
        self.update(&[0x80]);
        while self.buffer_len != 56 {
            self.update(&[0]);
        }
        // update() counted the padding in total; restore bit length.
        let length = bit_len.to_be_bytes();
        self.update(&length);
        let mut digest = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            digest[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        digest
    }
}

fn stream_chunk(index: u64) -> Vec<u8> {
    let mut tile = [0u8; 256];
    for (k, byte) in tile.iter_mut().enumerate() {
        *byte = ((k as u64 * 167 + index * 31) & 0xff) as u8;
    }
    let mut chunk = Vec::with_capacity(64 * 1024);
    for _ in 0..256 {
        chunk.extend_from_slice(&tile);
    }
    chunk
}

#[test]
fn daemon_spawn_binary_round_trip_1gib_streaming() {
    {
        let mut h = Sha256::new();
        h.update(b"abc");
        let digest: String = h.finish().iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            digest, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            "sha256 impl sanity"
        );
    }
    let mut fx = SpawnFixture::new();
    let (in_read, mut in_write) = cloexec_pipe();
    let (mut out_read, out_write) = cloexec_pipe();
    let err_write = out_write.try_clone().unwrap();
    let fds = vec![
        OwnedFd::from(in_read),
        OwnedFd::from(out_write),
        OwnedFd::from(err_write),
    ];
    let started_reply = fx
        .start(11, vec![b"/bin/cat".to_vec()], "stdio", fds, json!({}))
        .unwrap();
    let Reply::Value(started) = started_reply else {
        panic!("worker.start must return a value");
    };
    let worker_id = started["worker_id"].as_str().unwrap().to_owned();
    let lease = started["lease_token"].as_str().unwrap().to_owned();
    let producer = thread::spawn(move || {
        let mut hasher = Sha256::new();
        for index in 0..16_384u64 {
            let chunk = stream_chunk(index);
            hasher.update(&chunk);
            in_write.write_all(&chunk).unwrap();
        }
        drop(in_write);
        hasher.finish()
    });
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buf = [0u8; 65536];
    loop {
        match out_read.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                hasher.update(&buf[..n]);
                total += n as u64;
                if total >= 1024 * 1024 * 1024 {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => panic!("read: {e}"),
        }
    }
    assert_eq!(total, 1024 * 1024 * 1024);
    assert_eq!(
        hasher.finish(),
        producer.join().unwrap(),
        "1 GiB hash mismatch"
    );
    let status = fx.wait_exited(&worker_id, &lease);
    assert_eq!(status["exit_code"], 0);
}

// --- exec3a: admission unification, queue semantics, identity ---

fn exec_params(worktree: &Path, sleeper_pid: u32, key: &str, lease_token: Option<&str>) -> Value {
    let mut params = json!({
        "agent": "codex",
        "worktree": worktree,
        "pid": sleeper_pid,
        "program": "/bin/cat",
        "io_mode": "stdio",
        "idempotency_key": key,
    });
    if let Some(token) = lease_token {
        params["lease_token"] = json!(token);
    }
    params
}

#[test]
fn exec_prepare_queues_when_unfit_then_promotes_on_replay_with_lease() {
    // F1/F3/M-8a regression: reserve fits the ceiling (T-H) but not
    // A-H-sum. First prepare queues (no claim, no go-ahead); after
    // capacity frees, the SAME key+lease replay promotes exactly
    // once through decide; a wrong lease never promotes.
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[agents.codex]\nmemory_reserve_mb=256\n").unwrap();
    let backend = FakePlatform::default();
    backend.0.lock().unwrap().available = Some(1400 * MB);
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    let mut sleeper = Command::new("sleep").arg("30").spawn().unwrap();
    let params = exec_params(
        dir.path(),
        sleeper.id(),
        "exec-queue-key",
        Some("token-token-token-01"),
    );
    let Reply::Value(queued) = engine.handle(0, "exec.prepare", params.clone()).unwrap() else {
        panic!("queued reply value");
    };
    assert_eq!(queued["state"], json!("queued"), "{queued}");
    assert_eq!(queued["lease_token"], json!("token-token-token-01"));
    let rows = engine.store.reservations().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].state,
        vivarium_core::runtime_model::ReservationState::Queued
    );
    let reservation_id = rows[0].id.clone();

    // Wrong lease sees queued state without the token and cannot promote.
    backend.0.lock().unwrap().available = Some(7000 * MB);
    let mut wrong = params.clone();
    wrong["lease_token"] = json!("wrong-token-wrong-1");
    let Reply::Value(still) = engine.handle(0, "exec.prepare", wrong).unwrap() else {
        panic!("queued reply value");
    };
    assert_eq!(still["state"], json!("queued"), "{still}");
    assert!(
        still.get("lease_token").is_none(),
        "wrong lease must not echo a token: {still}"
    );
    assert_eq!(engine.store.reservations().unwrap().len(), 1);

    // Right lease replay promotes through decide and claims.
    let Reply::Value(claimed) = engine.handle(0, "exec.prepare", params).unwrap() else {
        panic!("claimed reply value");
    };
    assert_eq!(claimed["state"], json!("claimed"), "{claimed}");
    assert_eq!(claimed["reservation_id"], reservation_id);
    assert_eq!(claimed["lease_token"], json!("token-token-token-01"));
    let rows = engine.store.reservations().unwrap();
    assert_eq!(rows.len(), 1, "exactly one reservation");
    assert_eq!(
        rows[0].state,
        vivarium_core::runtime_model::ReservationState::Starting
    );
    sleeper.kill().unwrap();
    let _ = sleeper.wait();
}

#[test]
fn exec_prepare_terminal_replay_never_goes_ahead() {
    // F2 regression: a terminal idempotent replay returns the
    // terminal outcome as an error, never a fresh go-ahead.
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[agents.codex]\nmemory_reserve_mb=256\n").unwrap();
    let backend = FakePlatform::default();
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    let mut sleeper = Command::new("sleep").arg("30").spawn().unwrap();
    let params = exec_params(dir.path(), sleeper.id(), "exec-terminal-key", None);
    let Reply::Value(claimed) = engine.handle(0, "exec.prepare", params.clone()).unwrap() else {
        panic!("claimed value");
    };
    assert_eq!(claimed["state"], json!("claimed"));
    backend.0.lock().unwrap().exec_ended = true;
    engine.reconcile_execs();
    let rows = engine.store.reservations().unwrap();
    assert_eq!(
        rows[0].state,
        vivarium_core::runtime_model::ReservationState::Released
    );
    let err = engine.handle(0, "exec.prepare", params).unwrap_err();
    assert!(err.message.contains("already released"), "{err}");
    assert_eq!(engine.store.reservations().unwrap().len(), 1);
    sleeper.kill().unwrap();
    let _ = sleeper.wait();
}

#[test]
fn exec_prepare_dedups_by_workload_identity() {
    // B3 regression: a second prepare (new idempotency key) for the
    // same (pid, start_ticks, boot_id) reuses the live reservation.
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[agents.codex]\nmemory_reserve_mb=256\n").unwrap();
    let backend = FakePlatform::default();
    let mut engine = Engine::new(backend, paths).unwrap();
    let mut sleeper = Command::new("sleep").arg("30").spawn().unwrap();
    let first = exec_params(dir.path(), sleeper.id(), "exec-dedup-key-1", None);
    let Reply::Value(a) = engine.handle(0, "exec.prepare", first).unwrap() else {
        panic!("claimed value");
    };
    let second = exec_params(dir.path(), sleeper.id(), "exec-dedup-key-2", None);
    let Reply::Value(b) = engine.handle(0, "exec.prepare", second).unwrap() else {
        panic!("claimed value");
    };
    assert_eq!(a["reservation_id"], b["reservation_id"]);
    assert_eq!(a["owner_nonce"], b["owner_nonce"]);
    assert_eq!(engine.store.reservations().unwrap().len(), 1);
    sleeper.kill().unwrap();
    let _ = sleeper.wait();
}

#[test]
fn exec_prepare_binds_peer_pid() {
    // B2 regression: a socket peer whose pid differs from the
    // asserted request pid is refused before any reservation.
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[agents.codex]\nmemory_reserve_mb=256\n").unwrap();
    let backend = FakePlatform::default();
    let mut engine = Engine::new(backend, paths).unwrap();
    let mut sleeper = Command::new("sleep").arg("30").spawn().unwrap();
    let params = exec_params(dir.path(), sleeper.id(), "exec-peer-key", None);
    let err = engine
        .handle_with_fds(
            0,
            "exec.prepare",
            params.clone(),
            Vec::new(),
            Some(std::process::id()),
        )
        .unwrap_err();
    assert_eq!(err.code, -32602, "{err}");
    assert!(engine.store.reservations().unwrap().is_empty());
    let ok = engine
        .handle_with_fds(0, "exec.prepare", params, Vec::new(), Some(sleeper.id()))
        .unwrap();
    assert!(matches!(ok, Reply::Value(_)));
    sleeper.kill().unwrap();
    let _ = sleeper.wait();
}

#[test]
fn exec_restart_counts_starting_reservation_exactly_once() {
    // F4/M-2 regression: after restart a Starting exec reservation
    // is counted once in the ledger (not explicit+external), and
    // the count is released on end evidence.
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[agents.codex]\nmemory_reserve_mb=256\n").unwrap();
    let backend = FakePlatform::default();
    let mut sleeper = Command::new("sleep").arg("30").spawn().unwrap();
    let budget = |engine: &mut Engine<FakePlatform>| {
        let sample = engine.sample_admission_memory();
        engine
            .admission
            .check_memory(&sample, None)
            .available_for_new_bytes
    };
    let (engine, reservation_id) = {
        let mut engine = Engine::new(backend.clone(), paths.clone()).unwrap();
        let params = exec_params(dir.path(), sleeper.id(), "exec-restart-key", None);
        let Reply::Value(claimed) = engine.handle(0, "exec.prepare", params).unwrap() else {
            panic!("claimed value");
        };
        let id = claimed["reservation_id"].as_str().unwrap().to_owned();
        assert_eq!(
            budget(&mut engine),
            i128::from(5800 * MB) - i128::from(256 * MIB)
        );
        (engine, id)
    };
    drop(engine);
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    assert_eq!(
        budget(&mut engine),
        i128::from(5800 * MB) - i128::from(256 * MIB),
        "restart must count the Starting reservation exactly once"
    );
    sleeper.kill().unwrap();
    let _ = sleeper.wait();
    backend.0.lock().unwrap().exec_ended = true;
    engine.reconcile_execs();
    assert_eq!(
        engine
            .store
            .reservation(&reservation_id)
            .unwrap()
            .unwrap()
            .state,
        vivarium_core::runtime_model::ReservationState::Released
    );
    assert_eq!(
        budget(&mut engine),
        i128::from(5800 * MB),
        "ledger released on end"
    );
}

#[test]
fn sweep_terminalizes_orphaned_exec_reservations() {
    // B1/M-3 regression: ownership-less Starting and stale Queued
    // exec reservations (crash windows) are swept to Failed;
    // a live identity keeps holding.
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[agents.codex]\nmemory_reserve_mb=256\n").unwrap();
    let backend = FakePlatform::default();
    let mut engine = Engine::new(backend.clone(), paths.clone()).unwrap();
    let now = chrono::Utc::now().timestamp();
    let stale = now - 1000;
    // Ownership-less Starting (crash after claim, before record).
    {
        let mut rec = crate::store::NewReservation {
            id: Some("exec-orphan1".into()),
            reserved_bytes: 100,
            ..Default::default()
        };
        engine
            .store
            .create_reservation(std::mem::take(&mut rec), stale)
            .unwrap();
        let fitted = engine
            .store
            .fit_reservation("exec-orphan1", Some(1), stale)
            .unwrap();
        engine
            .store
            .claim_reservation("exec-orphan1", None, Some(fitted.generation), stale)
            .unwrap();
    }
    // Queued with ownership for a dead pid (crash after create+record).
    {
        let mut dead = Command::new("sleep").arg("5").spawn().unwrap();
        let dead_pid = dead.id();
        dead.kill().unwrap();
        let _ = dead.wait();
        engine
            .store
            .record_in_place_ownership(
                &AgentId("orphan2".into()),
                1,
                "nonce-orphan2",
                &vivarium_sys::ownership::boot_id().unwrap(),
                dead_pid,
                999_999,
                "/user.slice/user-1000.slice/vivarium.slice/agent-orphan2.scope",
                "codex",
                "",
            )
            .unwrap();
        let mut rec = crate::store::NewReservation {
            id: Some("exec-orphan2".into()),
            reserved_bytes: 100,
            ..Default::default()
        };
        engine
            .store
            .create_reservation(std::mem::take(&mut rec), stale)
            .unwrap();
    }
    engine.reconcile_execs();
    for id in ["exec-orphan1", "exec-orphan2"] {
        let record = engine.store.reservation(id).unwrap().unwrap();
        assert!(
            record.state.is_terminal(),
            "{id} must be swept terminal, got {:?}",
            record.state
        );
    }
}

#[test]
fn queued_spawn_does_not_block_fitting_run_backfill() {
    // E2-R3 regression: one shared decide order — a queued
    // DaemonSpawn at the head that does not fit must not stall a
    // later small run that backfills; when capacity frees the
    // spawn promotes exactly once.
    let mut fx = SpawnFixture::new();
    fx.backend.0.lock().unwrap().available = Some(1400 * MB);
    let (in_read, mut in_write) = cloexec_pipe();
    let (out_read, out_write) = cloexec_pipe();
    let err_write = out_write.try_clone().unwrap();
    let fds = vec![
        OwnedFd::from(in_read),
        OwnedFd::from(out_write),
        OwnedFd::from(err_write),
    ];
    let started_reply = fx
        .start(7, vec![b"/bin/cat".to_vec()], "stdio", fds, json!({}))
        .unwrap();
    let Reply::Value(started) = started_reply else {
        panic!("spawn reply");
    };
    assert_eq!(started["state"], json!("queued"), "{started}");
    let worker_id = started["worker_id"].as_str().unwrap().to_owned();
    let lease = started["lease_token"].as_str().unwrap().to_owned();

    // Small run joins behind the spawn head and backfills.
    let mut agent = row(fx._dir.path());
    agent.state = AgentState::Queued;
    agent.ownership = None;
    agent.estimate = 64 * MIB;
    agent.uncapped_estimate = Some(64 * MIB);
    agent.memory_max = 64 * MIB;
    fx.engine.put(agent.clone(), None).unwrap();
    fx.engine.enqueue(&agent).unwrap();
    fx.engine.tick().unwrap();
    fx.engine.await_work();
    assert_eq!(
        fx.engine.get(&agent.id).unwrap().state,
        AgentState::Running,
        "fitting run must backfill past the queued spawn"
    );
    assert_eq!(fx.backend.0.lock().unwrap().started, 1);
    assert!(
        fx.engine.spawns[&worker_id].pending.is_some(),
        "spawn still queued behind its reserve"
    );

    // Capacity frees: spawn promotes exactly once and works.
    fx.backend.0.lock().unwrap().available = Some(7000 * MB);
    fx.engine.reconcile_spawns();
    let worker = fx.engine.spawns.get(&worker_id).expect("spawn tracked");
    assert!(
        worker.pending.is_none(),
        "spawn promoted after capacity freed"
    );
    assert_ne!(worker.supervisor_pid, 0);
    in_write.write_all(b"after-backfill").unwrap();
    let got = read_exact_deadline(&out_read, b"after-backfill".len(), Duration::from_secs(10));
    assert_eq!(got, b"after-backfill");
    drop(in_write);
    let status = fx.wait_exited(&worker_id, &lease);
    assert_eq!(status["exit_code"], json!(0));
}

#[test]
fn exec_crash_after_create_before_claim_recovers_on_replay() {
    // Crash-point matrix (fake platform): daemon dies after the
    // Queued reservation + ownership row exist but before fit/claim.
    // Restart + same-key replay promotes with no duplicate.
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[agents.codex]\nmemory_reserve_mb=256\n").unwrap();
    let backend = FakePlatform::default();
    backend.0.lock().unwrap().available = Some(1400 * MB);
    let mut sleeper = Command::new("sleep").arg("30").spawn().unwrap();
    let params = exec_params(
        dir.path(),
        sleeper.id(),
        "exec-crash-key",
        Some("crash-token-123456"),
    );
    let reservation_id = {
        let mut engine = Engine::new(backend.clone(), paths.clone()).unwrap();
        let Reply::Value(queued) = engine.handle(0, "exec.prepare", params.clone()).unwrap() else {
            panic!("queued value");
        };
        assert_eq!(queued["state"], json!("queued"));
        queued["reservation_id"].as_str().unwrap().to_owned()
        // engine dropped here: crash before fit/claim
    };
    backend.0.lock().unwrap().available = Some(7000 * MB);
    let mut engine = Engine::new(backend, paths).unwrap();
    let Reply::Value(claimed) = engine.handle(0, "exec.prepare", params).unwrap() else {
        panic!("claimed value");
    };
    assert_eq!(claimed["state"], json!("claimed"), "{claimed}");
    assert_eq!(claimed["reservation_id"], reservation_id);
    assert_eq!(
        engine.store.reservations().unwrap().len(),
        1,
        "no duplicate reservation"
    );
    sleeper.kill().unwrap();
    let _ = sleeper.wait();
}

#[test]
fn exec_pid_reuse_is_not_ours() {
    // Crash-point matrix: same pid, different start ticks (recorded
    // identity corrupted/reused) must never verify as ours.
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[agents.codex]\nmemory_reserve_mb=256\n").unwrap();
    let backend = FakePlatform::default();
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    let mut sleeper = Command::new("sleep").arg("30").spawn().unwrap();
    let params = exec_params(dir.path(), sleeper.id(), "exec-reuse-key", None);
    let Reply::Value(claimed) = engine.handle(0, "exec.prepare", params).unwrap() else {
        panic!("claimed value");
    };
    let agent_id = claimed["agent_id"].as_str().unwrap().to_owned();
    let agent = AgentId(agent_id.clone());
    let fields = engine.store.ownership_fields(&agent).unwrap().unwrap();
    // The exec'd wrapper carries the nonce in its environment (set
    // by systemd-run --setenv at exec time); mirror that here.
    sleeper.kill().unwrap();
    let _ = sleeper.wait();
    let mut sleeper = Command::new("sleep")
        .arg("30")
        .env(
            "VIVARIUM_OWNER_NONCE",
            fields.owner_nonce.as_deref().unwrap(),
        )
        .spawn()
        .unwrap();
    let ticks2 = vivarium_sys::procfs::process(sleeper.id())
        .unwrap()
        .unwrap()
        .start_ticks;
    engine
        .store
        .record_in_place_ownership(
            &agent,
            fields.generation,
            fields.owner_nonce.as_deref().unwrap(),
            fields.boot_id.as_deref().unwrap(),
            sleeper.id(),
            ticks2,
            fields.cgroup.as_deref().unwrap(),
            fields.provider.as_deref().unwrap_or("codex"),
            fields.signature.as_deref().unwrap_or(""),
        )
        .unwrap();
    let fields = engine.store.ownership_fields(&agent).unwrap().unwrap();
    assert!(
        super::exec_identity_matches(&fields),
        "recorded identity verifies"
    );
    // Simulate pid reuse: same pid, wrong start ticks in the row.
    engine
        .store
        .record_in_place_ownership(
            &agent,
            fields.generation,
            fields.owner_nonce.as_deref().unwrap(),
            fields.boot_id.as_deref().unwrap(),
            sleeper.id(),
            fields.root_start_ticks.unwrap() as u64 + 999_999,
            fields.cgroup.as_deref().unwrap(),
            fields.provider.as_deref().unwrap_or("codex"),
            fields.signature.as_deref().unwrap_or(""),
        )
        .unwrap();
    let corrupted = engine.store.ownership_fields(&agent).unwrap().unwrap();
    assert!(
        !super::exec_identity_matches(&corrupted),
        "reused pid with wrong ticks must not verify as ours"
    );
    engine.reconcile_execs();
    let record = engine
        .store
        .reservation(&format!("exec-{agent_id}"))
        .unwrap()
        .unwrap();
    assert_eq!(
        record.state,
        vivarium_core::runtime_model::ReservationState::Starting,
        "unverified identity must not activate or release early"
    );
    sleeper.kill().unwrap();
    let _ = sleeper.wait();
}

#[test]
fn scheduler_panic_is_detected_as_fatal() {
    // B6 regression: the guard reports a panicking scheduler body
    // (serve() then exits) and a clean body as non-fatal.
    assert!(super::scheduler_panicked(|| panic!("boom")));
    assert!(!super::scheduler_panicked(|| {}));
}

#[test]
fn exec_prepare_via_lifecycle_lane_claims() {
    // B5: the scheduler dispatch path (Lifecycle worker prepares,
    // scheduler finishes) claims exactly like the direct handle path.
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[agents.codex]\nmemory_reserve_mb=256\n").unwrap();
    let backend = FakePlatform::default();
    let mut engine = Engine::new(backend, paths).unwrap();
    let mut sleeper = Command::new("sleep").arg("30").spawn().unwrap();
    let reply = request(
        &mut engine,
        "exec.prepare",
        exec_params(dir.path(), sleeper.id(), "exec-lane-key", None),
    )
    .unwrap();
    let Reply::Value(prepared) = reply else {
        panic!("claimed value");
    };
    assert_eq!(prepared["state"], json!("claimed"), "{prepared}");
    assert_eq!(engine.store.reservations().unwrap().len(), 1);
    sleeper.kill().unwrap();
    let _ = sleeper.wait();
}

#[test]
fn capacity_policy_skipped_on_unavailable_sample() {
    // F11 regression: with the reject capacity policy, an
    // UNAVAILABLE sample (budget 0) must not terminalize waiting
    // reservations; once measurement recovers the policy applies.
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(
        &paths.config,
        "[admission]\non_capacity_lost = \"reject\"\n",
    )
    .unwrap();
    let backend = FakePlatform::default();
    backend.0.lock().unwrap().cgroup_error = true;
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    let now = chrono::Utc::now().timestamp();
    engine
        .store
        .create_reservation(
            crate::store::NewReservation {
                id: Some("exec-f11".into()),
                reserved_bytes: 9000 * MIB,
                ..Default::default()
            },
            now,
        )
        .unwrap();
    engine.reconcile_reservations();
    let record = engine.store.reservation("exec-f11").unwrap().unwrap();
    assert_eq!(
        record.state,
        vivarium_core::runtime_model::ReservationState::Queued,
        "unavailable sample must skip the capacity policy: {record:?}"
    );
    backend.0.lock().unwrap().cgroup_error = false;
    engine.reconcile_reservations();
    let record = engine.store.reservation("exec-f11").unwrap().unwrap();
    assert_eq!(
        record.state,
        vivarium_core::runtime_model::ReservationState::Rejected,
        "oversized reservation rejected once measurement recovers: {record:?}"
    );
}

#[test]
fn ls_includes_live_exec_rows() {
    // D96: live exec workloads appear in `ls` like run workloads
    // (additive rows only; AgentView 19-field shape unchanged).
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[agents.codex]\nmemory_reserve_mb=256\n").unwrap();
    let backend = FakePlatform::default();
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    let mut sleeper = Command::new("sleep").arg("30").spawn().unwrap();
    let params = exec_params(dir.path(), sleeper.id(), "exec-ls-key", None);
    let Reply::Value(claimed) = engine.handle(0, "exec.prepare", params).unwrap() else {
        panic!("claimed value");
    };
    let agent_id = claimed["agent_id"].as_str().unwrap().to_owned();
    let Reply::Value(ls) = engine.handle(0, "ls", json!({})).unwrap() else {
        panic!("ls value");
    };
    let rows: Vec<Value> = ls.as_array().unwrap().clone();
    let row = rows
        .iter()
        .find(|row| row["id"].as_str() == Some(agent_id.as_str()))
        .expect("exec row in ls");
    assert_eq!(row["agent"], json!("codex"), "{row}");
    assert_eq!(row["state"], json!("Starting"), "{row}");
    assert_eq!(row["memory_reserve_bytes"], json!(256 * MIB), "{row}");
    assert_eq!(
        row.as_object().unwrap().len(),
        18,
        "AgentView serialized field set unchanged (outcome skipped when None, as for live run rows): {row}"
    );
    sleeper.kill().unwrap();
    let _ = sleeper.wait();
    backend.0.lock().unwrap().exec_ended = true;
    engine.reconcile_execs();
    let Reply::Value(ls) = engine.handle(0, "ls", json!({})).unwrap() else {
        panic!("ls value");
    };
    assert!(
        ls.as_array()
            .unwrap()
            .iter()
            .all(|row| row["id"].as_str() != Some(agent_id.as_str())),
        "finished exec rows leave ls: {ls}"
    );
}
