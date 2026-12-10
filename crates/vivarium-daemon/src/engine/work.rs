use std::sync::{
    atomic::{AtomicBool, AtomicU8, Ordering},
    mpsc::{RecvTimeoutError, TrySendError},
    Arc, Mutex,
};

use vivarium_core::pressure::{memory_level, Action, Level};
use vivarium_core::{PlatformError, PsiResource};

use super::enforce::{EndUsage, Monitor, PressureWork};
use super::*;

mod dispatch;
mod history;
mod launch;
mod lifecycle;
mod pool;

pub(super) use history::{HistoryRecord, RetryState};
pub(super) use launch::run_binary;
pub(super) use pool::{Busy, Lane, ProviderChanged, Responder, Task, Workers, skip_busy};
use lifecycle::Eviction;
use launch::{PreparedRun, launch};

const MONITOR_WORKERS: usize = 2;
const MONITOR_CAPACITY: usize = 8;
const CONTROL_WORKERS: usize = 2;
// Up to 64 RPC connections, with room for their follow-up build preparation.
const CONTROL_CAPACITY: usize = 128;
const STOP_WORKERS: usize = 2;
const STOP_CAPACITY: usize = 8;
const HISTORY_PENDING_CAPACITY: usize = 256;
const HISTORY_RETRY_LIMIT: u8 = 8;
const HISTORY_RETRY_MAX_DELAY: Duration = Duration::from_secs(60);
const HISTORY_FAILED_RETRY_DELAY: Duration = Duration::from_secs(300);
pub(super) const BUILD_CLEANUP_RETRY_LIMIT: u8 = 8;
pub(super) const BUILD_CLEANUP_RETRY_MAX_DELAY: Duration = Duration::from_secs(60);
pub(super) const BUILD_CLEANUP_FAILED_RETRY_DELAY: Duration = Duration::from_secs(300);
const COMPLETION_INTERVAL: Duration = Duration::from_millis(20);
const SLOW_STEP: Duration = Duration::from_millis(250);
const SLOW_STEP_LOG_INTERVAL: Duration = Duration::from_secs(60);
const CHECKPOINT_FROZEN: u8 = 1;
const CHECKPOINT_MEMORY_HIGH: u8 = 2;
pub(super) const STOP_PREEMPT: Duration = Duration::from_secs(5);
pub(super) const EVICT_SNAPSHOT_DEADLINE: Duration = Duration::from_secs(10);
pub(super) const RESTORE_RETRY_DELAY: Duration = Duration::from_secs(5);
const RESTORE_ERROR: &str = "failed to restore the checkpoint";
type Response = Result<Reply, RpcError>;

pub(super) enum Completion {
    Run(Run, Responder, Option<Instant>, Result<Box<PreparedRun>>),
    Build {
        client: u64,
        generation: u64,
        ownership: Box<OwnershipRecord>,
        result: Result<Option<BuildCgroup>>,
    },
    Agent(AgentId, u64, Duration, Box<Outcome>),
    Request(u64, Responder, Result<PreparedRequest>),
    BuildCleanup(BuildCgroup, bool, Result<bool>),
    #[cfg(test)]
    History,
    HistorySaved(HistoryRecord, Result<()>),
    ShimCleanup,
    ExecPrepare {
        peer_pid: Option<u32>,
        request: Box<ExecPrepare>,
        reply: Responder,
        deadline: Option<Instant>,
        prepared: Result<Box<PreparedExec>, RpcError>,
    },
}



pub(super) enum PreparedRequest {
    Attach(OwnershipRecord, Box<Command>, PathBuf),
    Hook(OwnershipRecord, String),
    Acquire(Box<gating::PreparedAcquire>),
    Poll(Option<OwnershipRecord>),
}

pub(super) enum Outcome {
    Launch(Result<()>, Option<OwnershipRecord>, Ownership),
    Stop(Result<Option<EndUsage>>),
    Evict(Result<u64>),
    Restore(Result<RestoreOutcome>),
    Monitor(Monitor),
    Pressure(Vec<(Action, Result<()>)>),
}

pub(super) enum Ownership {
    Verified,
    Exited(Metric<i32>, EndUsage),
    Unknown,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Work {
    Launch,
    Stop,
    Evict,
    Restore,
    Monitor,
    Pressure,
}

pub(super) struct Flight {
    generation: u64,
    superseded: Option<u64>,
    cancel: Arc<AtomicBool>,
    eviction: Option<Eviction>,
    restore_request: Option<(String, u64)>,
    pub(super) kind: Work,
    replies: Vec<Responder>,
    waiting_calls: Vec<(u64, String, Value, Responder)>,
}



impl<B: Backend> Engine<B> {
    pub(super) fn prepare_gate_build(
        &mut self,
        client: u64,
        generation: u64,
        ownership: OwnershipRecord,
        launcher: u32,
    ) -> Result<()> {
        self.submit_control(
            client,
            Box::new(move |backend| {
                let result = backend
                    .prepare_build(&ownership, launcher)
                    .context("cannot prepare the owned build cgroup");
                Completion::Build {
                    client,
                    generation,
                    ownership: Box::new(ownership),
                    result,
                }
            }),
        )
    }

    pub(super) fn queue_build_cleanup(&mut self, cgroup: BuildCgroup, tracked: bool) -> Result<()> {
        if tracked {
            let now = self.start.elapsed();
            if self.build_cleanups.contains(&cgroup.path)
                || self
                    .build_cleanup_retries
                    .get(&cgroup.path)
                    .is_some_and(|retry| now < retry.retry_at)
            {
                return Ok(());
            }
        }
        let path = cgroup.path.clone();
        // Discarded preparations reuse the control slot freed by their just
        // completed request. Periodic work can retry if the monitor pool fills.
        let lane = if tracked {
            Lane::Monitor
        } else {
            Lane::Control
        };
        let result = self.workers.submit(
            Box::new(move |backend| {
                let removed = backend.remove_build(&cgroup);
                Completion::BuildCleanup(cgroup, tracked, removed)
            }),
            lane,
        );
        if let Err(err) = result {
            if tracked && err.is::<Busy>() {
                self.defer_build_cleanup(
                    path,
                    self.start.elapsed(),
                    "monitor worker queue is full",
                );
                return Ok(());
            }
            return Err(err);
        }
        if tracked {
            self.build_cleanups.insert(path);
        }
        Ok(())
    }



}

fn restore_response(result: &RestoreOutcome) -> Reply {
    let mut response = json!({"saved": result.saved});
    if !result.preserved.is_empty() {
        response["preserved"] = json!(result
            .preserved
            .iter()
            .map(|path| {
                path.to_str()
                    .map_or_else(|| format!("{path:?}"), str::to_owned)
            })
            .collect::<Vec<_>>());
    }
    Reply::Value(response)
}

fn log_eviction_manifest(record: &OwnershipRecord) {
    const BUDGET: Duration = Duration::from_millis(150);
    const MAX_MANIFEST: usize = 1024;
    let output = vivarium_sys::run_bounded(
        Command::new("git")
            .args([
                "--no-optional-locks",
                "-c",
                "core.fsmonitor=false",
                "status",
                "--porcelain=v1",
                "--ignore-submodules=all",
            ])
            .current_dir(&record.worktree),
        BUDGET,
    );
    let Ok(mut output) = output else { return };
    if !output.status.success() {
        return;
    }
    let truncated = output.stdout.len() > MAX_MANIFEST;
    output.stdout.truncate(MAX_MANIFEST);
    let status = String::from_utf8_lossy(&output.stdout);
    let suffix = if truncated { " (truncated)" } else { "" };
    eprintln!(
        "vivarium: emergency eviction worktree status for {}: {status:?}{suffix}",
        record.agent
    );
}

/// Longest accepted RPC request id (bytes); mirrors the session-id cap.
const MAX_REQUEST_ID_LEN: usize = 128;

fn validate_request_id(request_id: Option<&str>) -> Result<(), RpcError> {
    if request_id.is_some_and(|id| id.is_empty() || id.len() > MAX_REQUEST_ID_LEN) {
        return Err(RpcError::invalid());
    }
    Ok(())
}

pub(super) fn work_error(err: &anyhow::Error) -> RpcError {
    use std::io::Write as _;
    if let Some(error) = err.downcast_ref::<RpcError>() {
        error.clone()
    } else if err.is::<Busy>() {
        RpcError::new(-32001, err.to_string())
    } else {
        // Callers only see the outer context; inner errors can name private
        // runtime state. Keep the cause chain in the daemon's own log.
        // Best effort: a failing stderr must never panic the scheduler thread.
        let _ = writeln!(std::io::stderr(), "vivarium: {err:#}");
        RpcError::domain(err.to_string())
    }
}

pub(super) fn check_cancelled(token: &AtomicBool) -> Result<()> {
    anyhow::ensure!(!token.load(Ordering::Acquire), "operation cancelled");
    Ok(())
}

pub(super) fn verify<B: Backend>(backend: &B, record: &OwnershipRecord) -> Result<()> {
    backend
        .verify(record)
        .context("cannot verify agent ownership")?;
    backend
        .register(record)
        .context("cannot register agent ownership")
}

/// Best-effort fill of the migration-8 boot id / cgroup inode for a new
/// Terminal launch. Read-only evidence gathering: any failure leaves the
/// fields unknown (v0.1 triple-match still applies) and never refuses.
fn fill_terminal_ownership_identity(store: &Store, record: &OwnershipRecord) {
    use std::os::unix::fs::MetadataExt;
    let boot_id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty());
    let cgroup_inode = vivarium_sys::cgroup::absolute(&record.cgroup)
        .and_then(|path| std::fs::metadata(&path).ok())
        .map(|m| m.ino());
    if boot_id.is_some() || cgroup_inode.is_some() {
        if let Err(err) =
            store.fill_ownership_identity(&record.agent, boot_id.as_deref(), cgroup_inode)
        {
            eprintln!("vivarium: cannot record ownership identity: {err}");
        }
    }
}


#[cfg(test)]
mod tests {
    use super::super::tests::{blocked_launch, eviction_fixture, paths, row, FakePlatform};
    use super::*;
    use crate::store::UsageSource;

    #[test]
    fn terminal_identity_fill_rejects_escaping_cgroup_paths() {
        for cgroup in ["/../../tmp", "/user.slice/../../etc"] {
            let dir = tempfile::TempDir::new().unwrap();
            let paths = paths(&dir);
            paths.prepare().unwrap();
            let engine = Engine::new(FakePlatform::default(), paths).unwrap();
            let agent = AgentId("a3f2".into());
            engine
                .store
                .record_in_place_ownership(
                    &agent,
                    1,
                    "nonce",
                    "boot",
                    4242,
                    99,
                    "/user.slice/user-1000.slice/vivarium.slice/agent-a3f2.scope",
                    "codex",
                    "sig",
                )
                .unwrap();
            let record = OwnershipRecord {
                agent: agent.clone(),
                owner_token: "tok".into(),
                tmux_socket: "s".into(),
                tmux_session: "sess".into(),
                root_pid: 4242,
                root_start_ticks: 99,
                cgroup: cgroup.into(),
                worktree: dir.path().to_owned(),
            };
            fill_terminal_ownership_identity(&engine.store, &record);
            let fields = engine.store.ownership_fields(&agent).unwrap().unwrap();
            assert_eq!(fields.cgroup_inode, None, "{cgroup}");
        }
    }

    fn sample() -> crate::store::Sample {
        crate::store::Sample {
            peak_bytes: 128 * MB,
            cpu_usec: 42,
            memory_source: UsageSource::Cgroup,
            cpu_source: UsageSource::Cgroup,
        }
    }

    fn allow_history_retry(engine: &mut Engine<FakePlatform>) {
        let retry_at = engine.pending_history.front().unwrap().retry_at;
        engine.start = Instant::now() - retry_at - Duration::from_secs(1);
        engine.submit_pending_history(engine.start.elapsed());
        engine.await_work();
    }

    #[test]
    fn history_queue_survives_monitor_saturation_and_deduplicates_sessions() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        let mut engine = Engine::new(FakePlatform::default(), paths).unwrap();
        let agent = row(dir.path());

        for _ in 0..MONITOR_CAPACITY {
            engine
                .workers
                .submit(Box::new(|_| Completion::History), Lane::Monitor)
                .unwrap();
        }
        engine.save_legacy_history(&agent, sample()).unwrap();
        engine.save_legacy_history(&agent, sample()).unwrap();
        assert_eq!(engine.pending_history.len(), 1);
        engine.await_work();
        allow_history_retry(&mut engine);

        let signature = CommandSignature::new(&agent.repo, &["codex".into()]);
        let key = signature_string(&signature).unwrap();
        assert_eq!(engine.store.samples(&key).unwrap().len(), 1);
        engine.save_legacy_history(&agent, sample()).unwrap();
        engine.await_work();
        assert_eq!(engine.store.samples(&key).unwrap().len(), 1);
        assert_eq!(engine.pending_history_ids.len(), 0);
    }

    #[test]
    fn history_retries_after_a_transient_database_failure() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        let mut engine = Engine::new(FakePlatform::default(), paths.clone()).unwrap();
        let agent = row(dir.path());
        let database = rusqlite::Connection::open(paths.state.join("vivarium.sqlite3")).unwrap();
        database
            .execute_batch(
                "CREATE TRIGGER reject_history BEFORE INSERT ON history
                 BEGIN SELECT RAISE(ABORT, 'temporary database failure'); END;",
            )
            .unwrap();

        engine.save_legacy_history(&agent, sample()).unwrap();
        engine.await_work();
        assert_eq!(engine.pending_history.front().unwrap().attempts, 1);
        database
            .execute_batch("DROP TRIGGER reject_history;")
            .unwrap();

        allow_history_retry(&mut engine);

        let signature = CommandSignature::new(&agent.repo, &["codex".into()]);
        assert_eq!(
            engine
                .store
                .samples(&signature_string(&signature).unwrap())
                .unwrap()
                .len(),
            1
        );
        assert!(engine.pending_history.is_empty());
    }

    #[test]
    fn persistent_history_failure_is_bounded_reported_and_retained_until_recovery() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        let mut engine = Engine::new(FakePlatform::default(), paths.clone()).unwrap();
        let agent = row(dir.path());
        let database = rusqlite::Connection::open(paths.state.join("vivarium.sqlite3")).unwrap();
        database
            .execute_batch(
                "CREATE TRIGGER reject_history BEFORE INSERT ON history
                 BEGIN SELECT RAISE(ABORT, 'persistent database failure'); END;",
            )
            .unwrap();

        engine.save_legacy_history(&agent, sample()).unwrap();
        engine.await_work();
        for _ in 1..HISTORY_RETRY_LIMIT {
            allow_history_retry(&mut engine);
        }
        let retained = engine.pending_history.front().unwrap();
        assert!(retained.failed);
        assert_eq!(retained.attempts, HISTORY_RETRY_LIMIT);
        assert_eq!(engine.history_failures, 1);
        assert_eq!(engine.pending_history.len(), 1);

        database
            .execute_batch("DROP TRIGGER reject_history;")
            .unwrap();
        allow_history_retry(&mut engine);

        let signature = CommandSignature::new(&agent.repo, &["codex".into()]);
        assert_eq!(
            engine
                .store
                .samples(&signature_string(&signature).unwrap())
                .unwrap()
                .len(),
            1
        );
        assert!(engine.pending_history.is_empty());
    }

    fn running_launch(engine: &mut Engine<FakePlatform>, repo: &Path) -> Agent {
        let mut agent = row(repo);
        agent.state = AgentState::Starting;
        engine.store.save(&agent, None).unwrap();
        engine
            .store
            .register_launch(
                agent.ownership.as_ref().unwrap(),
                "finished-agent",
                None,
                None,
                true,
                None,
            )
            .unwrap();
        agent = engine.store.agent(&agent.id).unwrap();
        agent.state = AgentState::Running;
        engine.put(agent.clone(), None).unwrap();
        agent
    }

    fn finish_launch(engine: &mut Engine<FakePlatform>, mut agent: Agent, sample: FinishedSample) {
        agent.ownership = None;
        engine
            .change_with_history(
                agent,
                AgentState::Done,
                "session_ended",
                None,
                Some(sample),
                None,
            )
            .unwrap();
    }

    fn clean_launch_sample() -> FinishedSample {
        FinishedSample {
            outcome: SampleOutcome::Clean,
            peak: Some(600),
            cpu: Some(95),
            limit: Some(1000),
            finished_at: 123,
        }
    }

    #[test]
    fn finished_history_retries_and_keeps_first_durable_sample_across_replay_and_restart() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        let mut engine = Engine::new(FakePlatform::default(), paths.clone()).unwrap();
        let agent = running_launch(&mut engine, dir.path());
        let launch = agent.launch.as_ref().unwrap().seq;
        let db = rusqlite::Connection::open(paths.state.join("vivarium.sqlite3")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_history BEFORE INSERT ON history
             BEGIN SELECT RAISE(ABORT, 'temporary database failure'); END;",
        )
        .unwrap();

        let sample = clean_launch_sample();
        finish_launch(&mut engine, agent.clone(), sample);
        engine.await_work();
        assert_eq!(
            engine.store.agent(&agent.id).unwrap().state,
            AgentState::Done
        );
        assert!(engine.store.samples("finished-agent").unwrap().is_empty());
        assert_eq!(engine.pending_history.front().unwrap().attempts, 1);
        db.execute_batch("DROP TRIGGER reject_history").unwrap();
        allow_history_retry(&mut engine);
        assert!(engine.pending_history_ids.is_empty());

        let duplicate = FinishedSample {
            outcome: SampleOutcome::OomKilled,
            peak: Some(900),
            ..sample
        };
        finish_launch(&mut engine, agent.clone(), duplicate);
        drop(engine);
        let mut engine = Engine::new(FakePlatform::default(), paths).unwrap();
        finish_launch(&mut engine, agent, duplicate);

        let mut query = db
            .prepare(
                "SELECT peak_bytes, cpu_usec, memory_source, cpu_source,
                        outcome, launch_seq, memory_limit, finished_at, sample_id
                 FROM history WHERE signature = 'finished-agent'",
            )
            .unwrap();
        let mut rows = query.query([]).unwrap();
        let stored = rows.next().unwrap().unwrap();
        assert_eq!(stored.get::<_, u64>(0).unwrap(), 600);
        assert_eq!(stored.get::<_, u64>(1).unwrap(), 95);
        assert_eq!(stored.get::<_, String>(2).unwrap(), "cgroup");
        assert_eq!(stored.get::<_, String>(3).unwrap(), "cgroup");
        assert_eq!(stored.get::<_, String>(4).unwrap(), "clean");
        assert_eq!(stored.get::<_, i64>(5).unwrap(), launch);
        assert_eq!(stored.get::<_, String>(6).unwrap(), "1000");
        assert_eq!(stored.get::<_, i64>(7).unwrap(), 123);
        assert_eq!(
            stored.get::<_, String>(8).unwrap(),
            FinishedSample::sample_id(launch)
        );
        assert!(rows.next().unwrap().is_none());
    }

    #[test]
    fn restart_retries_pending_finished_history_and_clears_it_after_insert() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        let mut engine = Engine::new(FakePlatform::default(), paths.clone()).unwrap();
        let agent = running_launch(&mut engine, dir.path());
        let launch = agent.launch.as_ref().unwrap().seq;
        let db = rusqlite::Connection::open(paths.state.join("vivarium.sqlite3")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_history BEFORE INSERT ON history
             BEGIN SELECT RAISE(ABORT, 'temporary database failure'); END;",
        )
        .unwrap();

        finish_launch(&mut engine, agent.clone(), clean_launch_sample());
        engine.await_work();
        assert_eq!(engine.pending_history.len(), 1);
        assert_eq!(engine.store.pending_history(1).unwrap(), [launch]);
        drop(engine);

        let mut engine = Engine::new(FakePlatform::default(), paths.clone()).unwrap();
        engine.await_work();
        let terminal = engine.store.agent(&agent.id).unwrap();
        assert_eq!(terminal.state, AgentState::Done);
        assert!(terminal.launch.is_none());
        assert!(engine.store.samples("finished-agent").unwrap().is_empty());
        assert_eq!(engine.pending_history.front().unwrap().attempts, 1);
        assert_eq!(engine.store.pending_history(1).unwrap(), [launch]);

        db.execute_batch("DROP TRIGGER reject_history").unwrap();
        allow_history_retry(&mut engine);
        assert!(engine.pending_history_ids.is_empty());
        assert!(engine.store.pending_history(1).unwrap().is_empty());
        drop(engine);

        let engine = Engine::new(FakePlatform::default(), paths).unwrap();
        let samples = engine.store.samples("finished-agent").unwrap();
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].peak_bytes, 600);
        assert!(engine.pending_history_ids.is_empty());
    }

    #[test]
    fn history_backlog_has_a_fixed_memory_limit() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        let mut engine = Engine::new(FakePlatform::default(), paths).unwrap();
        let (release, blocked) = mpsc::channel::<()>();
        let blocked = Arc::new(Mutex::new(blocked));
        for _ in 0..MONITOR_CAPACITY {
            let blocked = blocked.clone();
            engine
                .workers
                .submit(
                    Box::new(move |_| {
                        let _ = blocked.lock().unwrap().recv();
                        Completion::History
                    }),
                    Lane::Monitor,
                )
                .unwrap();
        }
        for index in 0..=HISTORY_PENDING_CAPACITY {
            let mut agent = row(dir.path());
            agent.id = AgentId(format!("agent-{index}"));
            if let Some(record) = &mut agent.ownership {
                record.agent = agent.id.clone();
            }
            let result = engine.save_legacy_history(&agent, sample());
            if index == HISTORY_PENDING_CAPACITY {
                assert!(result.is_err());
                assert!(!engine.pending_history_ids.contains("agent-256:90123:10"));
            } else {
                result.unwrap();
            }
        }
        assert_eq!(engine.pending_history.len(), HISTORY_PENDING_CAPACITY);
        assert_eq!(engine.pending_history_ids.len(), HISTORY_PENDING_CAPACITY);
        assert_eq!(engine.history_failures, 1);

        let agent = running_launch(&mut engine, dir.path());
        let launch = agent.launch.as_ref().unwrap().seq;
        let db = rusqlite::Connection::open(engine.paths.state.join("vivarium.sqlite3")).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_history BEFORE INSERT ON history
             BEGIN SELECT RAISE(ABORT, 'temporary database failure'); END;",
        )
        .unwrap();
        finish_launch(&mut engine, agent, clean_launch_sample());
        assert_eq!(engine.pending_history_ids.len(), HISTORY_PENDING_CAPACITY);
        assert!(!engine
            .pending_history_ids
            .contains(&FinishedSample::sample_id(launch)));
        assert_eq!(engine.store.pending_history(1).unwrap(), [launch]);

        drop(release);
        engine.await_work();
    }

    #[test]
    fn failed_launch_completion_reconciles_an_unowned_start_and_answers_callers() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        let mut engine = Engine::new(FakePlatform::default(), paths).unwrap();
        let mut agent = row(dir.path());
        agent.state = AgentState::Starting;
        agent.ownership = None;
        let id = agent.id.clone();
        engine.put(agent.clone(), None).unwrap();
        engine
            .admission
            .recover(job(&agent, true), Metric::Unavailable)
            .unwrap();
        let (reply, launched) = mpsc::channel();
        engine
            .submit(id.clone(), Work::Launch, |_, _| {
                Outcome::Launch(
                    Err(anyhow!("launch failed before spawning")),
                    None,
                    Ownership::Unknown,
                )
            })
            .unwrap()
            .replies
            .push(reply);
        let (reply, event) = mpsc::channel();
        engine.dispatch(1, "event", json!({"id":id,"kind":"running"}), reply);
        // Force the apply guard to fail while the durable row is still Starting.
        engine.agents.get_mut(&id).unwrap().state = AgentState::Queued;
        engine.await_work();
        for response in [launched, event] {
            let err = response.try_recv().unwrap().unwrap_err();
            assert_eq!(err.message, "agent changed during background work");
        }
        let durable = engine.store.agent(&id).unwrap();
        assert_eq!(durable.state, AgentState::Error);
        assert_eq!(durable.reason.as_deref(), Some("launch_interrupted"));
        assert!(!engine.admission.update_usage(&id, Metric::Unavailable));
        assert!(!engine.flights.contains_key(&id));
    }

    #[test]
    fn failed_owned_launch_completion_recovers_with_monitoring() {
        let dir = tempfile::TempDir::new().unwrap();
        let (mut engine, _, id, release) = blocked_launch(&dir);
        engine.agents.get_mut(&id).unwrap().state = AgentState::Queued;
        release.send(()).unwrap();
        engine.await_work();
        let durable = engine.store.agent(&id).unwrap();
        assert_eq!(durable.state, AgentState::Running);
        assert_eq!(durable.reason.as_deref(), Some("launch_recovered"));
        assert!(engine.admission.update_usage(&id, Metric::Unavailable));
    }

    #[test]
    fn third_tick_reconciles_a_start_with_no_flight() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        let mut engine = Engine::new(FakePlatform::default(), paths).unwrap();
        let mut agent = row(dir.path());
        agent.state = AgentState::Starting;
        agent.ownership = None;
        engine
            .admission
            .recover(job(&agent, true), Metric::Unavailable)
            .unwrap();
        engine.put(agent.clone(), None).unwrap();
        for tick in [0, 1] {
            engine.tick_at(Duration::from_secs(tick)).unwrap();
            assert_eq!(engine.get(&agent.id).unwrap().state, AgentState::Starting);
        }
        engine.tick_at(Duration::from_secs(2)).unwrap();
        assert_eq!(engine.get(&agent.id).unwrap().state, AgentState::Error);
        assert!(!engine
            .admission
            .update_usage(&agent.id, Metric::Unavailable));
    }

    #[test]
    fn stopping_an_unowned_orphan_releases_its_admission_reservation() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        let mut engine = Engine::new(FakePlatform::default(), paths).unwrap();
        let mut agent = row(dir.path());
        agent.state = AgentState::Starting;
        agent.ownership = None;
        engine
            .admission
            .recover(job(&agent, true), Metric::Unavailable)
            .unwrap();
        engine.put(agent.clone(), None).unwrap();
        let (reply, stopped) = mpsc::channel();
        engine.dispatch(1, "stop", json!({"id":agent.id}), reply);
        assert!(
            matches!(stopped.try_recv(), Ok(Ok(Reply::Value(value))) if value["state"] == "Done")
        );
        assert!(!engine
            .admission
            .update_usage(&agent.id, Metric::Unavailable));
    }

    #[test]
    fn full_lifecycle_queue_returns_busy_and_stop_still_completes() {
        let dir = tempfile::TempDir::new().unwrap();
        let (mut engine, _, id, release) = blocked_launch(&dir);
        release.send(()).unwrap();
        engine.await_work();
        let capacity = engine.workers.lifecycle.capacity;
        let (release, blocked) = mpsc::channel::<()>();
        let blocked = Arc::new(Mutex::new(blocked));
        for _ in 0..capacity {
            let blocked = blocked.clone();
            engine
                .workers
                .submit(
                    Box::new(move |_| {
                        // Disconnecting the channel at the end releases every task.
                        let _ = blocked.lock().unwrap().recv();
                        Completion::History
                    }),
                    Lane::Lifecycle,
                )
                .unwrap();
        }
        let (reply, run) = mpsc::channel();
        engine.dispatch(
            1,
            "run",
            json!({"agent":"codex","repo":dir.path(),"priority":"background"}),
            reply,
        );
        let err = run.try_recv().unwrap().unwrap_err();
        assert_eq!(err.code, -32001);
        assert_eq!(err.message, "vivarium daemon is busy, retry");
        let (reply, stop) = mpsc::channel();
        engine.dispatch(2, "stop", json!({"id":id}), reply);
        while engine.flights.contains_key(&id) {
            engine.await_completion();
        }
        assert!(matches!(stop.try_recv(), Ok(Ok(Reply::Value(value))) if value["state"] == "Done"));
        assert_eq!(engine.workers.lifecycle.pending, capacity);
        drop(release);
        engine.await_work();
        assert_eq!(engine.workers.pending(), 0);
    }

    #[test]
    fn full_monitor_queue_skips_the_tick_and_retries_sampling() {
        let dir = tempfile::TempDir::new().unwrap();
        let (mut engine, _, id, release) = blocked_launch(&dir);
        release.send(()).unwrap();
        engine.await_work();
        for _ in 0..MONITOR_CAPACITY {
            engine
                .workers
                .submit(Box::new(|_| Completion::History), Lane::Monitor)
                .unwrap();
        }
        engine.tick_at(Duration::ZERO).unwrap();
        assert!(!engine.flights.contains_key(&id));
        engine.await_work();
        engine.tick_at(SAMPLE_INTERVAL).unwrap();
        assert!(matches!(engine.flights[&id].kind, Work::Monitor));
        engine.await_work();
    }

    #[test]
    fn queued_checkpointed_eviction_upgrades_to_done() {
        let dir = tempfile::TempDir::new().unwrap();
        let (mut engine, _, id) = eviction_fixture(&dir, false);
        for _ in 0..STOP_CAPACITY {
            engine
                .workers
                .submit(Box::new(|_| Completion::History), Lane::Stop)
                .unwrap();
        }
        let mut agent = engine.get(&id).unwrap();
        engine.store.snapshot(&id, 1, &timestamp()).unwrap();
        agent.stop_intent = Some(StopIntent {
            state: AgentState::Evicted,
            reason: "memory_pressure".into(),
            checkpoint: Some(1),
            started: false,
        });
        engine.put(agent.clone(), None).unwrap();
        engine.queue_stop(agent, &mut Vec::new()).unwrap();
        assert!(!engine.flights.contains_key(&id));
        let intent = engine.store.agent(&id).unwrap().stop_intent.unwrap();
        assert_eq!(
            (intent.state, intent.checkpoint),
            (AgentState::Evicted, Some(1))
        );

        let (reply, stopped) = mpsc::channel();
        engine.dispatch(1, "stop", json!({"id":id}), reply);
        let intent = engine.store.agent(&id).unwrap().stop_intent.unwrap();
        assert_eq!(
            (intent.state, intent.checkpoint),
            (AgentState::Done, Some(1))
        );
        assert!(stopped.try_recv().is_err());
        engine.await_work();
        engine.tick_at(SAMPLE_INTERVAL).unwrap();
        engine.await_work();
        assert!(
            matches!(stopped.try_recv(), Ok(Ok(Reply::Value(value))) if value["state"] == "Done")
        );
        assert!(engine.admission.queue_position(&id).is_none());
    }

    #[test]
    fn queued_emergency_eviction_is_cancelled_when_pressure_clears() {
        let dir = tempfile::TempDir::new().unwrap();
        let (mut engine, _, id) = eviction_fixture(&dir, true);
        for _ in 0..STOP_CAPACITY {
            engine
                .workers
                .submit(Box::new(|_| Completion::History), Lane::Stop)
                .unwrap();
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
        assert!(!engine.flights.contains_key(&id));
        // A queued intention may reflect a prior critical sample. Only the
        // stop worker's fresh sample decides if it can terminate.
        engine.memory_critical = true;
        engine.await_work();
        engine
            .retry_stop(engine.get(&id).unwrap(), SAMPLE_INTERVAL)
            .unwrap();
        engine.await_work();
        let agent = engine.get(&id).unwrap();
        assert!(agent.ownership.is_some());
        assert!(agent.stop_intent.is_none());
        assert_eq!(agent.state, AgentState::Running);
        assert_eq!(
            agent.reason.as_deref(),
            Some("emergency_eviction_cancelled")
        );
    }

    #[test]
    fn snapshot_published_before_deadline_is_processed_even_if_drained_afterwards() {
        let dir = tempfile::TempDir::new().unwrap();
        let (mut engine, _, id) = eviction_fixture(&dir, false);
        engine.start_eviction(&id).unwrap();
        let deadline = engine.flights[&id].eviction.as_ref().unwrap().deadline;
        let completion = engine
            .workers
            .completions
            .recv_timeout(Duration::from_secs(1))
            .unwrap();
        assert!(
            matches!(&completion.1, Completion::Agent(_, _, finished_at, outcome)
            if *finished_at < deadline && matches!(outcome.as_ref(), Outcome::Evict(Ok(1))))
        );
        // Put the work already published back on the receive queue and let
        // the scheduler wake after the eviction's deadline.
        let (publish, pending) = mpsc::channel();
        let workers = std::mem::replace(&mut engine.workers.completions, pending);
        publish.send(completion).unwrap();
        engine.drain_work(deadline + Duration::from_millis(1));
        engine.workers.completions = workers;
        engine.await_work();

        assert!(engine.store.has_snapshot(&id, 1).unwrap());
        assert_eq!(engine.get(&id).unwrap().state, AgentState::Evicted);
    }

    #[test]
    fn full_stop_pool_preserves_the_intent_and_waiter_until_retry() {
        let dir = tempfile::TempDir::new().unwrap();
        let (mut engine, _, id, release) = blocked_launch(&dir);
        release.send(()).unwrap();
        engine.await_work();
        for _ in 0..STOP_CAPACITY {
            engine
                .workers
                .submit(Box::new(|_| Completion::History), Lane::Stop)
                .unwrap();
        }
        let (reply, stopped) = mpsc::channel();
        engine.dispatch(1, "stop", json!({"id":id}), reply);
        assert!(matches!(stopped.try_recv(), Err(mpsc::TryRecvError::Empty)));
        assert!(engine.store.agent(&id).unwrap().stop_intent.is_some());
        assert!(!engine.flights.contains_key(&id));
        engine.await_work();
        engine.tick_at(SAMPLE_INTERVAL).unwrap();
        engine.await_work();
        assert!(
            matches!(stopped.try_recv(), Ok(Ok(Reply::Value(value))) if value["state"] == "Done")
        );
        assert!(!engine.deferred_stops.contains_key(&id));
    }

    #[test]
    fn stop_waits_for_restore_completion_even_when_restore_fails() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        let mut engine = Engine::new(FakePlatform::default(), paths).unwrap();
        let mut agent = row(dir.path());
        agent.state = AgentState::Error;
        agent.ownership = None;
        engine.put(agent.clone(), None).unwrap();
        engine
            .submit(agent.id.clone(), Work::Restore, |_, _| {
                Outcome::Restore(Err(anyhow!("restore failed")))
            })
            .unwrap();
        let (reply, stopped) = mpsc::channel();
        engine.dispatch(1, "stop", json!({"id":agent.id}), reply);
        assert!(matches!(stopped.try_recv(), Err(mpsc::TryRecvError::Empty)));
        engine.await_work();
        assert!(
            matches!(stopped.try_recv(), Ok(Ok(Reply::Value(value))) if value["state"] == "Done")
        );
    }

    #[test]
    fn scheduler_slow_step_budget_and_rate_limit() {
        let dir = tempfile::TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        let mut engine = Engine::new(FakePlatform::default(), paths).unwrap();
        let slow = SLOW_STEP + Duration::from_millis(1);
        engine.log_slow_step("test", SLOW_STEP, Duration::ZERO);
        assert_eq!(engine.last_slow_step, None);
        engine.log_slow_step("test", slow, Duration::ZERO);
        engine.log_slow_step("test", slow, SAMPLE_INTERVAL);
        assert_eq!(engine.last_slow_step, Some(Duration::ZERO));
        engine.log_slow_step("test", slow, SLOW_STEP_LOG_INTERVAL);
        assert_eq!(engine.last_slow_step, Some(SLOW_STEP_LOG_INTERVAL));
    }

    #[test]
    fn stale_completion_cannot_replace_current_launch() {
        let dir = tempfile::TempDir::new().unwrap();
        let (mut engine, _, id, release) = blocked_launch(&dir);
        let generation = engine.flights[&id].generation;
        engine
            .complete_work(
                &id,
                generation - 1,
                Outcome::Launch(
                    Err(anyhow!("stale launch failure")),
                    None,
                    Ownership::Unknown,
                ),
            )
            .unwrap();
        assert_eq!(engine.flights[&id].generation, generation);
        assert_eq!(engine.get(&id).unwrap().state, AgentState::Starting);
        assert!(engine.store.agent(&id).unwrap().ownership.is_some());
        release.send(()).unwrap();
        engine.await_work();
        assert_eq!(engine.get(&id).unwrap().state, AgentState::Running);
    }

    #[test]
    fn failed_launch_before_registration_keeps_pending_restart() {
        // M-4 regression: pending_restart must survive a launch that
        // fails before registration, and clear only once a launch is
        // actually registered.
        let dir = tempfile::TempDir::new().unwrap();
        let (mut engine, _backend, id) = eviction_fixture(&dir, false);
        engine.start_eviction(&id).unwrap();
        engine.await_work();
        assert!(
            engine.store.agent(&id).unwrap().pending_restart.is_some(),
            "eviction must leave a pending restart"
        );
        // Reject the registration write, like
        // failed_registration_prevents_launch_and_releases_reservation.
        let database = paths(&dir).state.join("vivarium.sqlite3");
        let db = rusqlite::Connection::open(&database).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_registration BEFORE UPDATE ON agents
             WHEN json_extract(new.record, '$.reason') = 'launch_prepared'
             BEGIN SELECT RAISE(ABORT, 'registration rejected'); END;",
        )
        .unwrap();
        drop(db);

        engine.tick().unwrap();
        engine.await_work();
        assert!(
            engine.store.agent(&id).unwrap().pending_restart.is_some(),
            "launch failed before registration: resume context must survive"
        );

        let db = rusqlite::Connection::open(&database).unwrap();
        db.execute_batch("DROP TRIGGER reject_registration;")
            .unwrap();
        drop(db);
        let (reply, done) = mpsc::channel();
        engine.dispatch(1, "resume", json!({"id": id}), reply);
        engine.await_work();
        assert!(
            matches!(done.try_recv(), Ok(Ok(Reply::Value(value))) if value["state"] == "Running"),
            "resume after fixing registration must relaunch"
        );
        assert_eq!(
            engine.store.agent(&id).unwrap().pending_restart,
            None,
            "registered launch consumes the pending restart"
        );
    }
}
