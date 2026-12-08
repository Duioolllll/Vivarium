use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::thread;

use tempfile::TempDir;
use vivarium_core::{PlatformError, Psi, PsiResource};

use super::*;
use crate::rpc;
use crate::store::Sample;

#[derive(Default)]
struct FakeState {
    owned: bool,
    exited: bool,
    database: Option<PathBuf>,
    started: usize,
    fail_after_launch: bool,
    verified: usize,
    registered: usize,
    terminated: usize,
    limits: Vec<Limits>,
    snapshots: usize,
    pressure_full: bool,
}

#[derive(Clone, Default)]
struct FakePlatform(Arc<Mutex<FakeState>>);

impl Platform for FakePlatform {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            delegated_memory: true,
            ..Capabilities::default()
        }
    }
    fn host_memory(&self) -> Result<HostMemory, PlatformError> {
        Ok(HostMemory {
            total: 8 * 1000 * MB,
            available: 7 * 1000 * MB,
            ..UNKNOWN_MEMORY
        })
    }
    fn host_psi(&self, resource: PsiResource) -> Result<Metric<Psi>, PlatformError> {
        if resource == PsiResource::Memory && self.0.lock().unwrap().pressure_full {
            Ok(Metric::Value(Psi {
                full: Some(vivarium_core::PsiLine {
                    avg10: 10.0,
                    ..Default::default()
                }),
                ..Psi::default()
            }))
        } else {
            Ok(Metric::Unavailable)
        }
    }
    fn create_agent_scope(&self, _: &AgentId, _: &Limits) -> Result<(), PlatformError> {
        Ok(())
    }
    fn usage(&self, _: &AgentId) -> Result<CgroupUsage, PlatformError> {
        Ok(CgroupUsage {
            memory_current: 2140 * MB,
            memory_peak: Metric::Value(2200 * MB),
            swap_current: Metric::Unavailable,
            cpu_usage_usec: Metric::Value(50),
            pids: Metric::Value(2),
            oom_kill: Metric::Unavailable,
            memory_pressure: Metric::Unavailable,
        })
    }
    fn set_limits(&self, _: &AgentId, limits: &Limits) -> Result<(), PlatformError> {
        self.0.lock().unwrap().limits.push(limits.clone());
        Ok(())
    }
    fn reclaim(&self, _: &AgentId, _: u64) -> Result<u64, PlatformError> {
        Ok(0)
    }
    fn freeze_children(&self, _: &AgentId, _: bool) -> Result<(), PlatformError> {
        assert!(
            !self.0.lock().unwrap().pressure_full,
            "memory pressure must not freeze tasks"
        );
        Ok(())
    }
    fn terminate(&self, _: &AgentId, _: Duration) -> Result<usize, PlatformError> {
        let mut state = self.0.lock().unwrap();
        assert!(state.owned);
        assert!(state.verified > 0 && state.registered > 0);
        state.terminated += 1;
        state.owned = false;
        state.exited = true;
        Ok(0)
    }
}

impl Backend for FakePlatform {
    fn platform(&self) -> &dyn Platform {
        self
    }
    fn create_worktree(&self, repo: &Path, _: &AgentId, _: &[String]) -> Result<PathBuf> {
        Ok(repo.to_owned())
    }
    fn launch(
        &self,
        spec: &Launch<'_>,
        persist: impl FnOnce(&OwnershipRecord) -> Result<()>,
    ) -> Result<OwnershipRecord> {
        let record = record(&spec.id.0, spec.worktree);
        persist(&record)?;
        let mut state = self.0.lock().unwrap();
        if let Some(path) = &state.database {
            let rows = Store::open(path)?.agents()?;
            let persisted = rows.iter().find(|row| row.id == record.agent).unwrap();
            assert_eq!(persisted.ownership.as_ref(), Some(&record));
            assert_eq!(persisted.state, AgentState::Queued);
        }
        state.owned = true;
        state.exited = false;
        state.started += 1;
        if state.fail_after_launch {
            bail!("fixture failed after releasing the workload");
        }
        Ok(record)
    }
    fn verify(&self, _: &OwnershipRecord) -> Result<()> {
        let mut state = self.0.lock().unwrap();
        state.verified += 1;
        if !state.owned {
            bail!("private-session private-pid");
        }
        Ok(())
    }
    fn register(&self, _: &OwnershipRecord) -> Result<()> {
        self.0.lock().unwrap().registered += 1;
        Ok(())
    }
    fn exited(&self, _: &OwnershipRecord) -> Result<bool> {
        Ok(self.0.lock().unwrap().exited)
    }
    fn snapshot(&self, _: &OwnershipRecord, _: &[String]) -> Result<u64> {
        let mut state = self.0.lock().unwrap();
        assert!(state.owned);
        state.snapshots += 1;
        Ok(state.snapshots as u64)
    }
    fn restore(&self, _: &Path, _: &AgentId, _: u64, _: &[String]) -> Result<u64> {
        Ok(2)
    }
    fn attach(&self, _: &OwnershipRecord, _: &str) -> Command {
        Command::new("true")
    }
}

fn paths(dir: &TempDir) -> Paths {
    Paths {
        socket: dir.path().join("vivarium.sock"),
        state: dir.path().join("db"),
        runtime: dir.path().join("runtime"),
        config: dir.path().join("vivarium.toml"),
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

fn row(dir: &Path) -> Agent {
    Agent {
        id: AgentId("a3f2".into()),
        provider: "codex".into(),
        repo: dir.to_owned(),
        worktree: Some(dir.to_owned()),
        ownership: Some(record("a3f2", dir)),
        state: AgentState::Running,
        priority: Priority::Background,
        estimate: 1500 * MB,
        memory_max: 3000 * MB,
        reason: None,
        stop_intent: None,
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
        assert_eq!(engine.get(&agent.id).unwrap().state, AgentState::Error);
        let err = engine
            .handle(0, "stop", json!({"id":agent.id}))
            .unwrap_err();
        assert!(!err.message.contains("private"));
        let state = backend.0.lock().unwrap();
        assert_eq!(state.registered, 0);
        assert_eq!(state.terminated, 0);
    }
    backend.0.lock().unwrap().owned = true;
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    assert_eq!(backend.0.lock().unwrap().registered, 1);
    let Reply::Value(agents) = engine.handle(0, "ls", json!({})).unwrap() else {
        panic!()
    };
    let agents = agents.to_string();
    assert!(!agents.contains("private"));
    assert!(!agents.contains("90123"));
    assert_eq!(engine.stop(&agent.id).unwrap().state, AgentState::Done);
    assert_eq!(backend.0.lock().unwrap().terminated, 1);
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
    });
    let backend = FakePlatform::default();
    let mut engine = Engine::new(backend.clone(), paths.clone()).unwrap();
    engine.put(agent.clone(), None).unwrap();
    drop(engine);
    backend.0.lock().unwrap().owned = true;
    let engine = Engine::new(backend.clone(), paths).unwrap();
    assert_eq!(backend.0.lock().unwrap().terminated, 1);
    assert_eq!(engine.get(&agent.id).unwrap().state, AgentState::Evicted);
    assert_eq!(engine.admission.queue_position(&agent.id), Some(1));
    assert_eq!(
        engine.store.events(0).unwrap()[0].1.snapshot.as_deref(),
        Some("cp-1")
    );
}

#[test]
fn gate_timeout_preserves_order_and_never_grants_without_memory() {
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[gate.build]\nmax_wait_s=0\n").unwrap();
    let mut engine = Engine::new(FakePlatform::default(), paths).unwrap();
    let acquire = |engine: &mut Engine<FakePlatform>, client, argv: &[&str]| {
        let Reply::Value(reply) = engine
            .handle(
                client,
                "gate.acquire",
                json!({
                    "class":"build","argv":argv,"cwd":dir.path()
                }),
            )
            .unwrap()
        else {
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
    engine.tick().unwrap();
    assert_eq!(
        acquire(&mut engine, 3, &["cargo", "test"]),
        json!({"status":"granted"})
    );
    assert!(engine
        .handle(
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
    };
    engine.put(agent, Some(event.clone())).unwrap();
    let (mut client, server) = UnixStream::pair().unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let (scheduler, messages) = mpsc::sync_channel(4);
    let serving = thread::spawn(move || rpc::connection(server, 7, scheduler).unwrap());
    let worker = thread::spawn(move || {
        for message in messages {
            match message {
                Message::Request {
                    client,
                    method,
                    params,
                    reply,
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
    for tick in [0, 2, 4] {
        engine.start = Instant::now() - Duration::from_secs(tick);
        engine.tick().unwrap();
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
    assert!(engine.handle(0, "restore", json!({"id":agent.id})).is_err());
    assert!(engine
        .handle(0, "restore", json!({"id":agent.id,"cp":3}))
        .is_err());
    engine
        .handle(0, "restore", json!({"id":agent.id,"cp":1}))
        .unwrap();
    assert!(engine.store.has_snapshot(&agent.id, 2).unwrap());
    engine.stop(&agent.id).unwrap();
    assert!(engine.admission.queue_position(&agent.id).is_none());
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
    engine.host_memory = Some(backend.host_memory().unwrap());
    let db = rusqlite::Connection::open(database).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_registration BEFORE UPDATE ON agents
         WHEN json_extract(new.record, '$.reason') = 'launch_prepared'
         BEGIN SELECT RAISE(ABORT, 'registration rejected'); END;",
    )
    .unwrap();

    assert!(engine.enqueue(&agent).is_err());
    assert_eq!(backend.0.lock().unwrap().started, 0);
    let failed = engine.get(&agent.id).unwrap();
    assert_eq!(failed.state, AgentState::Error);
    assert!(failed.ownership.is_none());
    db.execute_batch("DROP TRIGGER reject_registration;")
        .unwrap();
    assert_eq!(engine.resume(&agent.id).unwrap().state, AgentState::Running);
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
    engine.host_memory = Some(backend.host_memory().unwrap());
    assert!(engine.enqueue(&agent).is_err());
    assert!(engine.get(&agent.id).unwrap().ownership.is_some());
    drop(engine);

    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    assert_eq!(engine.stop(&agent.id).unwrap().state, AgentState::Done);
    assert_eq!(backend.0.lock().unwrap().started, 1);
}
