use super::*;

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

#[test]
fn exec_prepare_reply_memory_max_is_additive_optional() {
    // D3: provider memory_max_mb travels in the reply only when
    // configured; absent otherwise (old-reply shape parses fine).
    for (config_text, expect) in [
        (
            "[agents.codex]\nmemory_reserve_mb=256\nmemory_max_mb=768\n",
            Some(768 * 1024 * 1024),
        ),
        ("[agents.codex]\nmemory_reserve_mb=256\n", None),
    ] {
        let dir = TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        std::fs::write(&paths.config, config_text).unwrap();
        let backend = FakePlatform::default();
        let mut engine = Engine::new(backend.clone(), paths).unwrap();
        let mut sleeper = Command::new("sleep").arg("30").spawn().unwrap();
        let params = json!({
            "agent": "codex",
            "worktree": dir.path(),
            "pid": sleeper.id(),
            "program": "/bin/cat",
            "io_mode": "stdio",
            "idempotency_key": "exec-max-key",
        });
        let Reply::Value(prepared) = engine.handle(0, "exec.prepare", params).unwrap() else {
            panic!("exec.prepare must return a value");
        };
        assert_eq!(prepared["memory_max_bytes"].as_u64(), expect, "{prepared}");
        sleeper.kill().unwrap();
        let _ = sleeper.wait();
        backend.0.lock().unwrap().exec_ended = true;
        engine.reconcile_execs();
    }
}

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

#[test]
fn stop_ends_exec_via_verified_cgroup_only_after_confirmation() {
    use vivarium_core::runtime_model::ReservationState;

    if skip_without_user_manager("stop_ends_exec_via_verified_cgroup_only_after_confirmation") {
        return;
    }
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[agents.codex]\nmemory_reserve_mb=256\n").unwrap();
    let backend = FakePlatform::default();
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    // The real flow sets VIVARIUM_OWNER_NONCE via systemd-run
    // --setenv; mirror it so identity verification can pass.
    let mut sleeper = Command::new("sleep")
        .arg("30")
        .env("VIVARIUM_OWNER_NONCE", "testnonce123")
        .spawn()
        .unwrap();
    let params = json!({
        "agent": "codex",
        "worktree": dir.path(),
        "pid": sleeper.id(),
        "program": "/bin/cat",
        "io_mode": "stdio",
        "idempotency_key": "exec-stop-key",
    });
    let Reply::Value(prepared) = engine.handle(0, "exec.prepare", params).unwrap() else {
        panic!("exec.prepare must return a value");
    };
    let agent_id = prepared["agent_id"].as_str().unwrap().to_string();
    let fields = engine
        .store
        .ownership_fields(&AgentId(agent_id.clone()))
        .unwrap()
        .unwrap();
    let expected_cgroup = fields.cgroup.clone().unwrap();
    // Align the recorded nonce with the sleeper's environment (the
    // real flow sets it via systemd-run --setenv at scope creation).
    engine
        .store
        .record_in_place_ownership(
            &AgentId(agent_id.clone()),
            fields.generation,
            "testnonce123",
            fields.boot_id.as_deref().unwrap(),
            sleeper.id(),
            fields.root_start_ticks.unwrap() as u64,
            fields.cgroup.as_deref().unwrap(),
            fields.provider.as_deref().unwrap_or("codex"),
            fields.signature.as_deref().unwrap_or(""),
        )
        .unwrap();

    // Stop must reach the verified cgroup kill (pre-fix: agent not found).
    let stopped = request(&mut engine, "stop", json!({"id": agent_id})).unwrap();
    assert!(matches!(stopped, Reply::Value(_)), "{stopped:?}");
    assert_eq!(backend.0.lock().unwrap().cgroup_kills, [expected_cgroup]);
    // Not released by stop itself: only confirmed end releases.
    let record = engine
        .store
        .reservation(&format!("exec-{agent_id}"))
        .unwrap()
        .unwrap();
    assert_eq!(record.state, ReservationState::Starting);

    sleeper.kill().unwrap();
    let _ = sleeper.wait();
    backend.0.lock().unwrap().exec_ended = true;
    engine.reconcile_execs();
    let record = engine
        .store
        .reservation(&format!("exec-{agent_id}"))
        .unwrap()
        .unwrap();
    assert_eq!(record.state, ReservationState::Released);
}

#[test]
fn stop_exec_identity_mismatch_refuses_without_kill() {
    use vivarium_core::runtime_model::ReservationState;

    if skip_without_user_manager("stop_exec_identity_mismatch_refuses_without_kill") {
        return;
    }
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
        "idempotency_key": "exec-stop-mismatch-key",
    });
    let Reply::Value(prepared) = engine.handle(0, "exec.prepare", params).unwrap() else {
        panic!("exec.prepare must return a value");
    };
    let agent_id = prepared["agent_id"].as_str().unwrap().to_string();
    let fields = engine
        .store
        .ownership_fields(&AgentId(agent_id.clone()))
        .unwrap()
        .unwrap();
    // Simulate PID reuse: same pid, wrong start ticks in the row.
    engine
        .store
        .record_in_place_ownership(
            &AgentId(agent_id.clone()),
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
    let err = request(&mut engine, "stop", json!({"id": agent_id})).unwrap_err();
    assert!(err.message.contains("identity mismatch"), "{err:?}");
    assert!(backend.0.lock().unwrap().cgroup_kills.is_empty());
    let record = engine
        .store
        .reservation(&format!("exec-{agent_id}"))
        .unwrap()
        .unwrap();
    assert_eq!(
        record.state,
        ReservationState::Starting,
        "not released on mismatch"
    );

    sleeper.kill().unwrap();
    let _ = sleeper.wait();
}

#[test]
fn sweep_releases_queued_exec_with_gone_client_immediately() {
    use vivarium_core::runtime_model::ReservationState;

    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[agents.codex]\nmemory_reserve_mb=256\n").unwrap();
    let backend = FakePlatform::default();
    let mut engine = Engine::new(backend, paths).unwrap();
    let mut sleeper = Command::new("sleep").arg("30").spawn().unwrap();
    let dead_pid = sleeper.id();
    let ticks = vivarium_sys::procfs::evidence(dead_pid)
        .unwrap()
        .unwrap()
        .process
        .start_ticks;
    sleeper.kill().unwrap();
    let _ = sleeper.wait();
    let now = chrono::Utc::now().timestamp();
    let created = engine
        .store
        .create_reservation(
            crate::store::NewReservation {
                id: Some("exec-d2dead0".into()),
                reserved_bytes: 256 * MIB,
                ttl_s: Some(crate::store::RESERVATION_TTL_DEFAULT_S),
                ..Default::default()
            },
            now,
        )
        .unwrap();
    assert_eq!(created.state, ReservationState::Queued);
    let agent = AgentId("d2dead0".into());
    engine
        .store
        .record_in_place_ownership(
            &agent,
            created.generation,
            "nonce0",
            &vivarium_sys::ownership::boot_id().unwrap(),
            dead_pid,
            ticks,
            "/user.slice/user-1000.slice/user@1000.service/vvtest.slice/agent-d2dead0.scope",
            "codex",
            "",
        )
        .unwrap();
    engine.reconcile_execs();
    let record = engine.store.reservation("exec-d2dead0").unwrap().unwrap();
    assert!(
        record.state.is_terminal(),
        "dead-client queued exec must release without the 120s grace: {record:?}"
    );
}

#[test]
fn sweep_never_releases_queued_exec_with_live_client() {
    use vivarium_core::runtime_model::ReservationState;

    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[agents.codex]\nmemory_reserve_mb=256\n").unwrap();
    let backend = FakePlatform::default();
    let mut engine = Engine::new(backend, paths).unwrap();
    let mut sleeper = Command::new("sleep").arg("30").spawn().unwrap();
    let ticks = vivarium_sys::procfs::evidence(sleeper.id())
        .unwrap()
        .unwrap()
        .process
        .start_ticks;
    let now = chrono::Utc::now().timestamp();
    let created = engine
        .store
        .create_reservation(
            crate::store::NewReservation {
                id: Some("exec-d2live0".into()),
                reserved_bytes: 256 * MIB,
                ttl_s: Some(crate::store::RESERVATION_TTL_DEFAULT_S),
                ..Default::default()
            },
            now,
        )
        .unwrap();
    let agent = AgentId("d2live0".into());
    engine
        .store
        .record_in_place_ownership(
            &agent,
            created.generation,
            "nonce0",
            &vivarium_sys::ownership::boot_id().unwrap(),
            sleeper.id(),
            ticks,
            "/user.slice/user-1000.slice/user@1000.service/vvtest.slice/agent-d2live0.scope",
            "codex",
            "",
        )
        .unwrap();
    engine.reconcile_execs();
    let record = engine.store.reservation("exec-d2live0").unwrap().unwrap();
    assert_eq!(
        record.state,
        ReservationState::Queued,
        "live client queued exec must never be released by the sweep"
    );
    sleeper.kill().unwrap();
    let _ = sleeper.wait();
}

#[test]
fn reconcile_derives_scope_path_when_recorded_empty() {
    use vivarium_core::runtime_model::ReservationState;

    if skip_without_user_manager("reconcile_derives_scope_path_when_recorded_empty") {
        return;
    }
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(&paths.config, "[agents.codex]\nmemory_reserve_mb=256\n").unwrap();
    let backend = FakePlatform::default();
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    let mut sleeper = Command::new("sleep")
        .arg("30")
        .env("VIVARIUM_OWNER_NONCE", "testnonce123")
        .spawn()
        .unwrap();
    let params = json!({
        "agent": "codex",
        "worktree": dir.path(),
        "pid": sleeper.id(),
        "program": "/bin/cat",
        "io_mode": "stdio",
        "idempotency_key": "exec-derived-key",
    });
    let Reply::Value(prepared) = engine.handle(0, "exec.prepare", params).unwrap() else {
        panic!("exec.prepare must return a value");
    };
    let agent_id = prepared["agent_id"].as_str().unwrap().to_string();
    let fields = engine
        .store
        .ownership_fields(&AgentId(agent_id.clone()))
        .unwrap()
        .unwrap();
    engine
        .store
        .record_in_place_ownership(
            &AgentId(agent_id.clone()),
            fields.generation,
            "testnonce123",
            fields.boot_id.as_deref().unwrap(),
            sleeper.id(),
            fields.root_start_ticks.unwrap() as u64,
            "",
            fields.provider.as_deref().unwrap_or("codex"),
            fields.signature.as_deref().unwrap_or(""),
        )
        .unwrap();
    sleeper.kill().unwrap();
    let _ = sleeper.wait();
    backend.0.lock().unwrap().exec_ended = true;
    engine.reconcile_execs();
    let record = engine
        .store
        .reservation(&format!("exec-{agent_id}"))
        .unwrap()
        .unwrap();
    assert_eq!(record.state, ReservationState::Released);
    let derived = vivarium_sys::cgroup::agent_scope_path(
        "vivarium.slice",
        &vivarium_sys::tmux::unit(&AgentId(agent_id.clone())),
    );
    let groups = backend.0.lock().unwrap().exec_ended_groups.clone();
    assert!(
        groups.iter().any(|g| g == &derived && derived.is_some()),
        "ended check must use the derived scope path, got {groups:?} derived={derived:?}"
    );
}

#[test]
fn tick_with_queued_exec_head_does_not_fail() {
    // D4: a queued exec ticket at the queue head must not abort
    // the tick with "agent not found" (it has no Agent row).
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
        "exec-tick-queued-key",
        Some("tick-token-12345"),
    );
    let Reply::Value(queued) = engine.handle(0, "exec.prepare", params).unwrap() else {
        panic!("queued reply value");
    };
    assert_eq!(queued["state"], json!("queued"), "{queued}");
    engine.tick().unwrap();
    engine.tick().unwrap();
    let rows = engine.store.reservations().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].state,
        vivarium_core::runtime_model::ReservationState::Queued
    );
    sleeper.kill().unwrap();
    let _ = sleeper.wait();
}

#[test]
fn tick_admitted_exec_then_replay_claims_once_without_double_count() {
    // D4: tick decide() may consume the exec ticket and count its
    // reserve in the ledger before the client replay. The replay
    // must claim exactly once (no Duplicate error, no double
    // count), and the tick itself must not fail.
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
        "exec-tick-admitted-key",
        Some("tick-token-67890"),
    );
    let Reply::Value(queued) = engine.handle(0, "exec.prepare", params.clone()).unwrap() else {
        panic!("queued reply value");
    };
    assert_eq!(queued["state"], json!("queued"), "{queued}");
    let agent_id = queued["agent_id"].as_str().unwrap().to_owned();
    let agent = AgentId(agent_id.clone());

    backend.0.lock().unwrap().available = Some(7000 * MB);
    let baseline = {
        let sample = engine.sample_admission_memory();
        engine
            .admission
            .check_memory(&sample, None)
            .available_for_new_bytes
    };
    engine.tick().unwrap();
    assert_eq!(
        engine.admission.queue_position(&agent),
        None,
        "tick decide consumed the exec ticket"
    );
    let after_tick = {
        let sample = engine.sample_admission_memory();
        engine
            .admission
            .check_memory(&sample, None)
            .available_for_new_bytes
    };
    assert_eq!(
        after_tick,
        baseline - i128::from(256 * MIB),
        "ledger counts the exec reserve exactly once after tick decide"
    );

    let Reply::Value(claimed) = engine.handle(0, "exec.prepare", params).unwrap() else {
        panic!("claimed reply value");
    };
    assert_eq!(claimed["state"], json!("claimed"), "{claimed}");
    assert_eq!(
        engine.store.reservations().unwrap().len(),
        1,
        "exactly one reservation"
    );
    let after_claim = {
        let sample = engine.sample_admission_memory();
        engine
            .admission
            .check_memory(&sample, None)
            .available_for_new_bytes
    };
    assert_eq!(
        after_claim, after_tick,
        "replay claim must not double-count"
    );
    sleeper.kill().unwrap();
    let _ = sleeper.wait();
}

#[test]
fn run_agent_behind_queued_exec_head_is_admitted_and_ticks_stay_ok() {
    // D4 head-of-line: ticks must not abort on the exec head while
    // a run agent waits behind it; the run agent is admitted once
    // capacity frees.
    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    assert!(Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir.path())
        .status()
        .unwrap()
        .success());
    std::fs::write(&paths.config, "[agents.codex]\nmemory_reserve_mb=256\n").unwrap();
    let backend = FakePlatform::default();
    backend.0.lock().unwrap().available = Some(1400 * MB);
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    let mut sleeper = Command::new("sleep").arg("30").spawn().unwrap();
    let params = exec_params(
        dir.path(),
        sleeper.id(),
        "exec-head-key",
        Some("head-token-123456"),
    );
    let Reply::Value(queued) = engine.handle(0, "exec.prepare", params).unwrap() else {
        panic!("queued reply value");
    };
    assert_eq!(queued["state"], json!("queued"), "{queued}");
    // Queue a run agent behind the exec head directly in the
    // admission queue (RPC run submission is covered elsewhere).
    let mut run_agent = row(dir.path());
    run_agent.state = AgentState::Queued;
    run_agent.estimate = 256 * MIB;
    let run_id = run_agent.id.clone();
    engine.agents.insert(run_id.clone(), run_agent.clone());
    engine.store.save(&run_agent, None).unwrap();
    let sample = engine.sample_admission_memory();
    let decision = engine
        .admission
        .submit(
            vivarium_core::admission::Job {
                id: run_id.clone(),
                priority: vivarium_core::Priority::Interactive,
                expected_peak_bytes: Some(256 * MIB),
            },
            sample,
        )
        .unwrap();
    assert!(
        !decision.admitted(),
        "run must queue behind capacity: {decision:?}"
    );
    backend.0.lock().unwrap().available = Some(7000 * MB);
    for _ in 0..5 {
        engine.tick().unwrap();
    }
    engine.await_work();
    let agent = engine.get(&run_id).unwrap();
    assert_ne!(
        agent.state,
        AgentState::Queued,
        "run agent behind the exec head must be admitted"
    );
    sleeper.kill().unwrap();
    let _ = sleeper.wait();
}

#[test]
fn stop_exec_root_gone_kills_scope_only_when_inode_matches() {
    use vivarium_core::runtime_model::ReservationState;

    for (inode_delta, expect_kill) in [(0u64, true), (1u64, false)] {
        let dir = TempDir::new().unwrap();
        let paths = paths(&dir);
        paths.prepare().unwrap();
        std::fs::write(&paths.config, "[agents.codex]\nmemory_reserve_mb=256\n").unwrap();
        let backend = FakePlatform::default();
        let mut engine = Engine::new(backend.clone(), paths).unwrap();
        let mut sleeper = Command::new("sleep")
            .arg("30")
            .env("VIVARIUM_OWNER_NONCE", "testnonce123")
            .spawn()
            .unwrap();
        let params = json!({
            "agent": "codex",
            "worktree": dir.path(),
            "pid": sleeper.id(),
            "program": "/bin/cat",
            "io_mode": "stdio",
            "idempotency_key": "exec-rootgone-key",
        });
        let Reply::Value(prepared) = engine.handle(0, "exec.prepare", params).unwrap() else {
            panic!("exec.prepare must return a value");
        };
        let agent_id = prepared["agent_id"].as_str().unwrap().to_string();
        let agent = AgentId(agent_id.clone());
        let fields = engine.store.ownership_fields(&agent).unwrap().unwrap();
        // Point the recorded scope at the real root cgroup (inode
        // available in tests) with the aligned nonce, mimicking a
        // filled row whose root then exits leaving scope children.
        engine
            .store
            .record_in_place_ownership(
                &agent,
                fields.generation,
                "testnonce123",
                fields.boot_id.as_deref().unwrap(),
                sleeper.id(),
                fields.root_start_ticks.unwrap() as u64,
                "/",
                fields.provider.as_deref().unwrap_or("codex"),
                fields.signature.as_deref().unwrap_or(""),
            )
            .unwrap();
        let live_inode = vivarium_sys::cgroup::inode_of("/").unwrap();
        engine
            .store
            .fill_in_place_cgroup(&agent, "/", live_inode + inode_delta)
            .unwrap();
        sleeper.kill().unwrap();
        let _ = sleeper.wait();

        let stopped = request(&mut engine, "stop", json!({"id": agent_id}));
        if expect_kill {
            assert!(stopped.is_ok(), "{stopped:?}");
            assert_eq!(backend.0.lock().unwrap().cgroup_kills, ["/".to_string()]);
            backend.0.lock().unwrap().exec_ended = true;
            engine.reconcile_execs();
            let record = engine
                .store
                .reservation(&format!("exec-{agent_id}"))
                .unwrap()
                .unwrap();
            assert_eq!(record.state, ReservationState::Released);
        } else {
            let err = stopped.unwrap_err();
            assert!(err.message.contains("identity mismatch"), "{err:?}");
            assert!(backend.0.lock().unwrap().cgroup_kills.is_empty());
            let record = engine
                .store
                .reservation(&format!("exec-{agent_id}"))
                .unwrap()
                .unwrap();
            assert_eq!(record.state, ReservationState::Starting);
        }
    }
}

#[test]
fn exec_reject_policy_replay_refuses_and_ends_reservation() {
    use vivarium_core::runtime_model::ReservationState;

    let dir = TempDir::new().unwrap();
    let paths = paths(&dir);
    paths.prepare().unwrap();
    std::fs::write(
        &paths.config,
        "[admission]\non_capacity_lost = \"reject\"\n[agents.codex]\nmemory_reserve_mb=256\n",
    )
    .unwrap();
    let backend = FakePlatform::default();
    backend.0.lock().unwrap().available = Some(1400 * MB);
    let mut engine = Engine::new(backend.clone(), paths).unwrap();
    let mut sleeper = Command::new("sleep").arg("30").spawn().unwrap();
    let params = exec_params(
        dir.path(),
        sleeper.id(),
        "exec-reject-key",
        Some("reject-token-1234"),
    );
    let Reply::Value(queued) = engine.handle(0, "exec.prepare", params.clone()).unwrap() else {
        panic!("queued reply value");
    };
    assert_eq!(queued["state"], json!("queued"), "{queued}");
    let agent_id = queued["agent_id"].as_str().unwrap().to_owned();
    let agent = AgentId(agent_id.clone());

    // Capacity collapses below the reserve (slice ceiling under
    // the reserve); tick decide rejects and removes the ticket
    // (store row remains for now).
    backend.0.lock().unwrap().cgroup_limit = Some(empty_cgroup(128 * MIB));
    engine.tick().unwrap();
    assert_eq!(
        engine.admission.queue_position(&agent),
        None,
        "reject policy must remove the exec ticket"
    );
    let record = engine
        .store
        .reservation(&format!("exec-{agent_id}"))
        .unwrap()
        .unwrap();
    assert_eq!(
        record.state,
        ReservationState::Rejected,
        "tick capacity policy already ended the row: {record:?}"
    );

    // Capacity returns; the replay must still refuse with the
    // direct capacity shape (CLI exit 78), not loop forever on a
    // generic terminal error.
    backend.0.lock().unwrap().cgroup_limit = None;
    backend.0.lock().unwrap().available = Some(7000 * MB);
    let err = engine.handle(0, "exec.prepare", params).unwrap_err();
    assert_eq!(
        err.code,
        vivarium_core::runtime_model::RpcErrorCode::Capacity.code(),
        "{err:?}"
    );
    assert!(err.message.starts_with("capacity: "), "{}", err.message);
    assert_eq!(
        err.data.as_ref().and_then(|data| data["code"].as_str()),
        Some("capacity"),
        "{err:?}"
    );
    let record = engine
        .store
        .reservation(&format!("exec-{agent_id}"))
        .unwrap()
        .unwrap();
    assert!(
        record.state.is_terminal(),
        "rejected exec reservation must end, got {:?}",
        record.state
    );
    sleeper.kill().unwrap();
    let _ = sleeper.wait();
}

#[test]
fn exec_wait_policy_replay_stays_queued() {
    use vivarium_core::runtime_model::ReservationState;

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
        "exec-wait-key",
        Some("wait-token-123456"),
    );
    let Reply::Value(queued) = engine.handle(0, "exec.prepare", params.clone()).unwrap() else {
        panic!("queued reply value");
    };
    assert_eq!(queued["state"], json!("queued"), "{queued}");
    engine.tick().unwrap();
    let Reply::Value(again) = engine.handle(0, "exec.prepare", params).unwrap() else {
        panic!("queued reply value");
    };
    assert_eq!(again["state"], json!("queued"), "{again}");
    let rows = engine.store.reservations().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, ReservationState::Queued);
    sleeper.kill().unwrap();
    let _ = sleeper.wait();
}

/// The exec scope path is derived from the test process's own
/// `user@<uid>.service` cgroup (as in production). Hosts without a
/// systemd user manager (e.g. CI containers) cannot derive it; the
/// product then refuses to stop (fail closed), which these tests do
/// not cover. Skip loudly there instead of failing.
fn skip_without_user_manager(test: &str) -> bool {
    if vivarium_sys::cgroup::user_manager_group().is_some() {
        return false;
    }
    eprintln!("SKIPPED {test}: no systemd user manager in /proc/self/cgroup");
    true
}
