use super::*;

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
fn d1008_restore_completion_with_agent_already_in_ledger() {
    let dir = TempDir::new().unwrap();
    let (mut engine, _backend, id) = eviction_fixture(&dir, false);
    // Evicted agent with a checkpoint, still held in the admission
    // ledger (as after daemon-recovery re-registration) but with no
    // queue ticket.
    let mut agent = engine.get(&id).unwrap();
    agent.state = AgentState::Evicted;
    agent.ownership = None;
    engine.put(agent.clone(), None).unwrap();
    engine
        .store
        .snapshot(&id, 1, "2026-12-11T00:00:00+09:00")
        .unwrap();
    let probe = engine.admission.submit(
        job(&agent, true),
        vivarium_core::admission::AdmissionSample::UNAVAILABLE,
    );
    assert!(
        matches!(
            probe,
            Err(vivarium_core::admission::AdmissionError::Duplicate(_))
        ),
        "setup: agent must already be in the ledger, got {probe:?}"
    );
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    engine
        .start_restore(&id, 1, Some("d1008".into()), Some(reply_tx), None)
        .unwrap();
    engine.await_work();
    let reply = reply_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("restore reply")
        .expect("restore completion must reply Ok when the agent is already admitted");
    let Reply::Value(value) = reply else {
        panic!("expected value reply, got {reply:?}");
    };
    assert_eq!(value["saved"], json!(2), "{value}");
}
