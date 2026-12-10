#[cfg(test)]
use std::path::{Path, PathBuf};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
#[cfg(test)]
use vivarium_core::config::ResourceSources;
#[cfg(test)]
use vivarium_core::history::{BinaryIdentity, SampleOutcome};
#[cfg(test)]
use vivarium_core::runtime_model::{ReservationEvent, ReservationState, reservation_transition};
#[cfg(test)]
use vivarium_core::{AgentState, OwnershipRecord, Priority};
use vivarium_core::{AgentId, Event, PlatformError};
#[cfg(test)]
use vivarium_providers::{RestartKind, ResumeUnsupported};
use vivarium_sys::worktree::CheckpointRegistration;
#[cfg(test)]
use vivarium_sys::worktree::{RestorePlan, RestoreUpdate};

#[cfg(test)]
use crate::providers::WorkFileStatus;
#[cfg(test)]
use vivarium_core::config::CapacityLostPolicy;
const RESTORE_RECEIPTS: usize = 1024;




pub(crate) struct Store(Connection);

mod agents;
mod builds;
mod ownership;
mod reservations;
mod restarts;
mod restores;
mod samples;
mod schema;

pub(crate) use agents::{Agent, StopIntent};
#[cfg(test)]
pub(crate) use agents::AgentLaunch;
pub(crate) use builds::Build;

pub(crate) use samples::{FinishedSample, Sample, Throttle, UsageSource};

pub(crate) use ownership::OwnershipFields;

pub(crate) use reservations::{
    MAX_IDEMPOTENCY_KEY_LEN, MAX_LEASE_TOKEN_LEN, MIN_LEASE_TOKEN_LEN, NewReservation,
    ReservationError, ReservationRecord, RESERVATION_TTL_DEFAULT_S, hash_lease_token,
};
#[cfg(test)]
pub(crate) use reservations::{
    IDEMPOTENCY_RETENTION_S, RESERVATION_TTL_MAX_S, reservation_params_hash, sha256_hex,
};


pub(crate) struct CheckpointRow<'a> {
    store: &'a Store,
    agent: &'a AgentId,
    restore: Option<(&'a str, u64)>,
}

impl CheckpointRegistration for CheckpointRow<'_> {
    fn reserved(&self) -> Result<Option<(u64, String)>, PlatformError> {
        let Some((request_id, target)) = self.restore else {
            return Ok(None);
        };
        let lookup = || -> Result<_> {
            let saved = self
                .store
                .0
                .query_row(
                    "SELECT s.number, s.oid, r.target FROM restore_snapshots r
                 JOIN snapshots s ON (s.agent, s.number) = (r.agent, r.saved)
                 WHERE r.agent = ?1 AND r.request_id = ?2",
                    params![self.agent.0, request_id],
                    |row| {
                        Ok((
                            row.get::<_, u64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, u64>(2)?,
                        ))
                    },
                )
                .optional()?;
            if let Some((number, oid, requested)) = saved {
                anyhow::ensure!(
                    target == requested,
                    "request ID already used for a different checkpoint"
                );
                return Ok(Some((number, oid)));
            }
            Ok(None)
        };
        lookup()
            .map_err(|err| PlatformError::Other(format!("recover pre-restore checkpoint: {err}")))
    }

    fn prepare(&self, minimum: u64, commit: &str) -> Result<u64, PlatformError> {
        let register = || -> Result<u64> {
            let tx = self.store.0.unchecked_transaction()?;
            let number = tx.query_row(
                "INSERT INTO snapshots (agent, number, ts, oid, status)
                 SELECT ?1, MAX(?2, COALESCE(MAX(number), 0) + 1), ?3, ?4, 'pending'
                 FROM snapshots WHERE agent = ?1
                 RETURNING number",
                params![self.agent.0, minimum, crate::engine::timestamp(), commit],
                |row| row.get(0),
            )?;
            if let Some((request_id, target)) = self.restore {
                tx.execute(
                    "INSERT INTO restore_snapshots (agent, request_id, target, saved)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![self.agent.0, request_id, target, number],
                )?;
            }
            tx.commit()?;
            Ok(number)
        };
        register().map_err(|err| PlatformError::Other(format!("register checkpoint: {err}")))
    }

    fn complete(&self, number: u64) -> Result<(), PlatformError> {
        self.store
            .0
            .execute(
                "UPDATE snapshots SET status = 'complete' WHERE agent = ?1 AND number = ?2",
                params![self.agent.0, number],
            )
            .map_err(|err| PlatformError::Other(format!("complete checkpoint: {err}")))?;
        Ok(())
    }
}

impl Store {



    pub fn event(&self, event: &Event) -> Result<i64> {
        self.0.execute(
            "INSERT INTO events (json) VALUES (?1)",
            [serde_json::to_string(event)?],
        )?;
        Ok(self.0.last_insert_rowid())
    }

    pub fn update_event_count(&self, seq: i64, count: u64) -> Result<()> {
        self.0.execute(
            "UPDATE events SET json = json_set(json, '$.count', ?2) WHERE seq = ?1",
            params![seq, count],
        )?;
        Ok(())
    }


    fn insert_event(tx: &Transaction<'_>, event: &Event) -> Result<()> {
        tx.execute(
            "INSERT INTO events (json) VALUES (?1)",
            [serde_json::to_string(event)?],
        )?;
        Ok(())
    }

    pub fn events(&self, after: i64) -> Result<Vec<(i64, Event)>> {
        let mut statement = self
            .0
            .prepare("SELECT seq, json FROM events WHERE seq > ?1 ORDER BY seq LIMIT 256")?;
        let rows =
            statement.query_map([after], |row| Ok((row.get(0)?, row.get::<_, String>(1)?)))?;
        rows.map(|row| {
            let (sequence, json) = row?;
            Ok((sequence, serde_json::from_str(&json)?))
        })
        .collect()
    }


}



#[cfg(test)]
mod tests {
    use super::*;
    use vivarium_core::{config::AdmissionConfig, history::quantile};

    #[test]
    fn opens_history_from_both_parents_and_the_original_base() {
        // DDL from a621675, 478d438, a0f2acb (v1), and 8c21f48 (v3).
        const SHARED: &str = "
            CREATE TABLE IF NOT EXISTS agents (
                id TEXT PRIMARY KEY,
                record TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS events (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                json TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS history_signature ON history (signature, seq);
            CREATE TABLE IF NOT EXISTS docker_reservations (
                id TEXT PRIMARY KEY,
                record TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS builds (
                id TEXT PRIMARY KEY,
                record TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS snapshots (
                agent TEXT NOT NULL,
                number INTEGER NOT NULL,
                ts TEXT NOT NULL,
                PRIMARY KEY (agent, number)
            );";
        const BASE_HISTORY: &str = "
            CREATE TABLE IF NOT EXISTS history (
                seq INTEGER PRIMARY KEY,
                signature TEXT NOT NULL,
                peak_bytes INTEGER NOT NULL,
                cpu_usec INTEGER NOT NULL,
                memory_source TEXT NOT NULL DEFAULT 'unknown',
                cpu_source TEXT NOT NULL DEFAULT 'unknown'
            );";
        const UPSTREAM_HISTORY: &str = "
            CREATE TABLE IF NOT EXISTS history (
                seq INTEGER PRIMARY KEY,
                signature TEXT NOT NULL,
                peak_bytes INTEGER NOT NULL,
                cpu_usec INTEGER NOT NULL,
                memory_source TEXT NOT NULL DEFAULT 'unknown',
                cpu_source TEXT NOT NULL DEFAULT 'unknown',
                sample_id TEXT
            );
            CREATE UNIQUE INDEX IF NOT EXISTS history_sample_id
            ON history (sample_id) WHERE sample_id IS NOT NULL;";
        const FEATURE_HISTORY: &str = "
            CREATE TABLE IF NOT EXISTS history (
                seq INTEGER PRIMARY KEY,
                signature TEXT NOT NULL,
                peak_bytes INTEGER NOT NULL,
                cpu_usec INTEGER NOT NULL,
                memory_source TEXT NOT NULL DEFAULT 'unknown',
                cpu_source TEXT NOT NULL DEFAULT 'unknown',
                outcome TEXT NOT NULL DEFAULT 'unknown',
                launch_seq INTEGER,
                memory_limit TEXT,
                finished_at INTEGER
            );
            CREATE TABLE IF NOT EXISTS agent_launches (
                seq INTEGER PRIMARY KEY,
                signature TEXT NOT NULL,
                binary TEXT,
                manual_max TEXT
            );
            CREATE INDEX IF NOT EXISTS launches_command ON agent_launches (signature, binary, seq);";
        const RESTORE_SCHEMA: &str = "
            CREATE TABLE restore_operations (
                    seq INTEGER PRIMARY KEY,
                    agent TEXT NOT NULL,
                    request_id TEXT,
                    target INTEGER NOT NULL,
                    saved INTEGER NOT NULL,
                    before_tree TEXT NOT NULL,
                    after_tree TEXT NOT NULL,
                    complete INTEGER NOT NULL DEFAULT 0,
                    UNIQUE (agent, request_id)
                );
            CREATE UNIQUE INDEX restore_pending ON restore_operations (agent) WHERE NOT complete;";

        for (history_schema, version) in [
            (BASE_HISTORY, 0),
            (UPSTREAM_HISTORY, 0),
            (FEATURE_HISTORY, 1),
            (FEATURE_HISTORY, 3),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("db");
            let old = Connection::open(&path).unwrap();
            old.execute_batch(history_schema).unwrap();
            old.execute_batch(SHARED).unwrap();
            old.execute_batch(
                "INSERT INTO snapshots (agent, number, ts) VALUES ('agent', 1, 'old');
                 INSERT INTO history (signature, peak_bytes, cpu_usec, memory_source, cpu_source)
                     VALUES ('existing', 600, 95, 'cgroup', 'cgroup'),
                            ('existing', 500, 80, 'unknown', 'unknown');",
            )
            .unwrap();
            let mut existing = ("unknown", None, None, None, None);
            if history_schema == UPSTREAM_HISTORY {
                old.execute_batch(
                    "UPDATE history SET sample_id = 'upstream-session' WHERE seq = 1",
                )
                .unwrap();
                existing.4 = Some("upstream-session");
            }
            if version >= 1 {
                old.execute_batch(
                    "INSERT INTO agent_launches (seq, signature) VALUES (1, 'existing');
                     UPDATE history SET outcome = 'oom_killed', launch_seq = 1,
                         memory_limit = '700', finished_at = 7 WHERE seq = 1;",
                )
                .unwrap();
                old.pragma_update(None, "user_version", version).unwrap();
                existing = ("oom_killed", Some(1), Some("700"), Some(7), None);
            }
            if version >= 3 {
                old.execute_batch(
                    "ALTER TABLE snapshots ADD COLUMN oid TEXT;
                     ALTER TABLE snapshots ADD COLUMN status TEXT NOT NULL DEFAULT 'complete';",
                )
                .unwrap();
                old.execute_batch(RESTORE_SCHEMA).unwrap();
                old.execute_batch(
                    "INSERT INTO restore_operations
                         (agent, request_id, target, saved, before_tree, after_tree, complete)
                     VALUES ('agent', 'restore-1', 1, 2, 'before', 'after', 1);",
                )
                .unwrap();
            }
            drop(old);

            for _ in 0..2 {
                let store = Store::open(&path).unwrap();
                let version_after = store
                    .0
                    .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                    .unwrap();
                assert_eq!(version_after, 11);
                for table in ["provider_session_ids", "agent_restarts"] {
                    let exists: bool = store
                        .0
                        .query_row(
                            "SELECT EXISTS (SELECT 1 FROM sqlite_master
                             WHERE type = 'table' AND name = ?1)",
                            [table],
                            |row| row.get(0),
                        )
                        .unwrap();
                    assert!(exists, "migration 10 table {table}");
                }
                let has_unique_partial_index: bool = store
                    .0
                    .query_row(
                        "SELECT EXISTS (SELECT 1 FROM pragma_index_list('history')
                          WHERE name = 'history_sample_id' AND [unique] AND partial)",
                        [],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert!(has_unique_partial_index);
                let samples = store.samples("existing").unwrap();
                assert_eq!(samples.len(), 2);
                assert_eq!(samples[1].peak_bytes, 600);
                assert_eq!(samples[1].cpu_usec, 95);
                assert_eq!(samples[1].memory_source, UsageSource::Cgroup);
                assert_eq!(samples[1].cpu_source, UsageSource::Cgroup);
                for (seq, (outcome, launch, limit, finished, id)) in
                    [(1, existing), (2, ("unknown", None, None, None, None))]
                {
                    store
                        .0
                        .query_row(
                            "SELECT outcome, launch_seq, memory_limit, finished_at, sample_id
                             FROM history WHERE seq = ?1",
                            [seq],
                            |row| {
                                assert_eq!(row.get::<_, String>(0)?, outcome);
                                assert_eq!(row.get::<_, Option<i64>>(1)?, launch);
                                assert_eq!(row.get::<_, Option<String>>(2)?.as_deref(), limit);
                                assert_eq!(row.get::<_, Option<i64>>(3)?, finished);
                                assert_eq!(row.get::<_, Option<String>>(4)?.as_deref(), id);
                                Ok(())
                            },
                        )
                        .unwrap();
                }
                let snapshot: (String, Option<String>, String) = store
                    .0
                    .query_row(
                        "SELECT ts, oid, status FROM snapshots WHERE agent = 'agent' AND number = 1",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .unwrap();
                assert_eq!(snapshot, ("old".into(), None, "complete".into()));
                assert_eq!(
                    store
                        .restore_result(&AgentId("agent".into()), "restore-1")
                        .unwrap()
                        .map(|(target, outcome)| (target, outcome.saved, outcome.preserved)),
                    (version == 3).then_some((1, 2, Vec::new()))
                );

                let sample_id = existing.4.unwrap_or("new-session");
                store.sample_once("dedup", &samples[0], sample_id).unwrap();
                store.sample_once("dedup", &samples[1], sample_id).unwrap();
                let dedup = store.samples("dedup").unwrap();
                if existing.4.is_some() {
                    assert!(dedup.is_empty());
                } else {
                    assert_eq!(dedup.len(), 1);
                    assert_eq!(dedup[0].peak_bytes, 500);
                }
            }
        }
    }

    #[test]
    fn migration_10_applies_on_migration_8_and_9_shaped_databases() {
        // Migration 9 is reserved for the paused A-6 work; migration 10
        // must land cleanly on a current migration-8 DB and on a DB
        // already stamped 9 with foreign tables present.
        for version in [8_i64, 9_i64] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("db");
            {
                let old = Connection::open(&path).unwrap();
                old.execute_batch(
                    "CREATE TABLE agents (id TEXT PRIMARY KEY, record TEXT NOT NULL);
                     CREATE TABLE agent_ownership (agent TEXT PRIMARY KEY);",
                )
                .unwrap();
                if version == 9 {
                    old.execute_batch("CREATE TABLE a6_reserved_marker (x TEXT);")
                        .unwrap();
                }
                old.pragma_update(None, "user_version", version).unwrap();
            }
            let agent_id = AgentId("w4-agent".into());
            for _ in 0..2 {
                let mut store = Store::open(&path).unwrap();
                let version_after = store
                    .0
                    .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
                    .unwrap();
                assert_eq!(version_after, 11, "from version {version}");

                if store.session_id_for_launch(11).unwrap().is_none() {
                    assert_eq!(store.latest_session_id(&agent_id).unwrap(), None);
                }
                store.record_session_id(11, &agent_id, "sess-1").unwrap();
                store.record_session_id(12, &agent_id, "sess-1").unwrap();
                assert_eq!(
                    store.session_id_for_launch(11).unwrap().as_deref(),
                    Some("sess-1")
                );
                assert_eq!(
                    store.latest_session_id(&agent_id).unwrap().as_deref(),
                    Some("sess-1")
                );
                store
                    .record_restart(
                        12,
                        &agent_id,
                        RestartKind::SessionResume,
                        None,
                        WorkFileStatus::PreservedByCheckpoint,
                        Some("sess-1"),
                    )
                    .unwrap();
                store
                    .record_restart(
                        13,
                        &agent_id,
                        RestartKind::ProcessRerun,
                        Some(&ResumeUnsupported::NotSupported("generic".into())),
                        WorkFileStatus::Unknown,
                        None,
                    )
                    .unwrap();
                let resumed = store.restart_for_launch(12).unwrap().unwrap();
                assert_eq!(resumed.agent, agent_id);
                assert_eq!(resumed.kind, RestartKind::SessionResume);
                assert_eq!(resumed.diagnostic, None);
                assert_eq!(
                    resumed.work_file_status,
                    WorkFileStatus::PreservedByCheckpoint
                );
                assert_eq!(resumed.resumed_session_id.as_deref(), Some("sess-1"));
                let rerun = store.restart_for_launch(13).unwrap().unwrap();
                assert_eq!(rerun.kind, RestartKind::ProcessRerun);
                assert_eq!(
                    rerun.diagnostic,
                    Some(ResumeUnsupported::NotSupported("generic".into()))
                );
                assert_eq!(rerun.work_file_status, WorkFileStatus::Unknown);
                assert_eq!(rerun.resumed_session_id, None);
                assert!(store.restart_for_launch(99).unwrap().is_none());

                // Pending-restart clearing is guarded on Starting.
                let agent: Agent = serde_json::from_value(serde_json::json!({
                    "id": agent_id, "provider": "codex", "repo": "/repo",
                    "state": "Starting", "priority": "interactive",
                    "estimate": 100, "memory_max": 100,
                    "pending_restart": {"work_files": "preserved_by_checkpoint"}
                }))
                .unwrap();
                store.save(&agent, None).unwrap();
                store.clear_pending_restart(&agent_id).unwrap();
                assert_eq!(store.agent(&agent_id).unwrap().pending_restart, None);
                let mut running = store.agent(&agent_id).unwrap();
                running.state = AgentState::Running;
                store.save(&running, None).unwrap();
                assert!(store.clear_pending_restart(&agent_id).is_err());
            }
        }
    }

    #[test]
    fn restore_receipt_pruning_keeps_unfinished_operations() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("db")).unwrap();
        let agent: Agent = serde_json::from_value(serde_json::json!({
            "id": "test", "provider": "test-agent", "repo": "/repo",
            "state": "Done", "priority": "interactive", "estimate": 100, "memory_max": 100
        }))
        .unwrap();
        let receipt = |store: &Store, agent: &AgentId, request: &str| {
            store
                .restore_result(agent, request)
                .unwrap()
                .map(|(target, result)| (target, result.saved))
        };
        let mut plan = RestorePlan {
            saved: 1,
            before: "before".into(),
            after: "after".into(),
            after_index: None,
            checkout_ready: None,
        };
        let interrupted = AgentId("interrupted".into());
        store
            .prepare_restore(&interrupted, Some("pending"), 1, &plan)
            .unwrap();
        for i in 0..=RESTORE_RECEIPTS {
            plan.saved += 1;
            store
                .prepare_restore(&agent.id, Some(&i.to_string()), 1, &plan)
                .unwrap();
            store
                .save_agent(&agent, None, None, Some(plan.saved))
                .unwrap();
        }

        assert!(receipt(&store, &agent.id, "0").is_none());
        assert_eq!(receipt(&store, &agent.id, "1"), Some((1, 3)));
        assert_eq!(
            store
                .pending_restore(&interrupted)
                .unwrap()
                .unwrap()
                .plan
                .saved,
            1
        );
        let mut late = agent.clone();
        late.id = interrupted;
        store.save_agent(&late, None, None, Some(1)).unwrap();
        assert_eq!(receipt(&store, &late.id, "pending"), Some((1, 1)));
        assert!(receipt(&store, &agent.id, "1").is_none());
        assert_eq!(receipt(&store, &agent.id, "2"), Some((1, 4)));
    }

    #[test]
    fn interrupted_restore_preserves_staging_and_replays_its_receipt() {
        use std::process::Command;
        use vivarium_sys::worktree;

        for checkout_recorded in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let git = |cwd: &Path, args: &[&str]| {
                let output = Command::new("git")
                    .current_dir(cwd)
                    .args(args)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "git {args:?}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                String::from_utf8(output.stdout).unwrap().trim().to_owned()
            };
            git(root, &["init", "--template=", "-q"]);
            std::fs::write(root.join("staged"), "base").unwrap();
            std::fs::write(root.join("working"), "base").unwrap();
            git(root, &["add", "staged", "working"]);
            git(
                root,
                &[
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.org",
                    "commit",
                    "-qm",
                    "initial",
                ],
            );

            let id = AgentId("restore".into());
            let path = worktree::create(root, &id, &[]).unwrap();
            let staged = path.join("staged");
            let working = path.join("working");
            std::fs::write(&working, "target working").unwrap();
            let db = root.join("db");
            let store = Store::open(&db).unwrap();
            let target =
                worktree::snapshot_registered(&path, &id, &[], &store.checkpoint_registration(&id))
                    .unwrap();
            std::fs::write(&working, "before working").unwrap();
            let request = Some("interrupted");
            let failed = worktree::restore_registered(
                &path,
                &id,
                target,
                &[],
                &store.restore_registration(&id, request, target),
                |update| {
                    if matches!(update, RestoreUpdate::CheckoutReady(_)) {
                        assert_eq!(std::fs::read_to_string(&working).unwrap(), "target working");
                        if checkout_recorded {
                            store.journal_restore(&id, request, target, update).unwrap();
                        }
                        return Err(PlatformError::Other("interrupted at CheckoutReady".into()));
                    }
                    store.journal_restore(&id, request, target, update).unwrap();
                    Ok(())
                },
            );
            assert!(matches!(
                failed,
                Err(PlatformError::Other(message)) if message == "interrupted at CheckoutReady"
            ));
            drop(store);

            // Git is free to stage a blob after the restore releases index.lock.
            std::fs::write(&staged, "newly staged blob").unwrap();
            git(&path, &["add", "staged"]);
            let blob = git(&path, &["rev-parse", ":staged"]);
            std::fs::write(&staged, "later unstaged edit").unwrap();
            std::fs::write(&working, "later working edit").unwrap();

            let store = Store::open(&db).unwrap();
            let pending = store.pending_restore(&id).unwrap().unwrap();
            assert_eq!(pending.plan.checkout_ready.is_some(), checkout_recorded);
            let gitdir = git(&path, &["rev-parse", "--absolute-git-dir"]);
            let stage =
                Path::new(&gitdir).join(format!("vivarium-restore-{}.index", pending.plan.saved));
            assert!(stage.is_file());
            let mut expected = vec![PathBuf::from("staged")];
            if !checkout_recorded {
                expected.push(PathBuf::from("working"));
            }
            let interrupted =
                worktree::recover_restore(&path, &id, target, &pending.plan, |result| {
                    assert_eq!(result.preserved, expected);
                    store.record_restore_checkout(&id, result).unwrap();
                    Err(PlatformError::Other(
                        "interrupted before consuming stage".into(),
                    ))
                });
            assert!(matches!(
                interrupted,
                Err(PlatformError::Other(message)) if message == "interrupted before consuming stage"
            ));
            assert!(stage.is_file());
            drop(store);

            let mut store = Store::open(&db).unwrap();
            let pending = store.pending_restore(&id).unwrap().unwrap();
            assert_eq!(pending.plan.checkout_ready.as_ref(), Some(&expected));
            for _ in 0..2 {
                let result = worktree::recover_restore(&path, &id, target, &pending.plan, |_| {
                    panic!("the preservation report is already durable")
                })
                .unwrap();
                assert!(!stage.exists());
                assert_eq!(result.preserved, expected);
                assert_eq!(git(&path, &["rev-parse", ":staged"]), blob);
                assert_eq!(git(&path, &["show", ":staged"]), "newly staged blob");
                assert_eq!(
                    std::fs::read_to_string(&staged).unwrap(),
                    "later unstaged edit"
                );
                assert_eq!(
                    std::fs::read_to_string(&working).unwrap(),
                    "later working edit"
                );
            }
            let agent: Agent = serde_json::from_value(serde_json::json!({
                "id": id, "provider": "test-agent", "repo": root, "worktree": path,
                "state": "Done", "priority": "interactive", "estimate": 100, "memory_max": 100
            }))
            .unwrap();
            store
                .save_agent(&agent, None, None, Some(pending.plan.saved))
                .unwrap();
            drop(store);

            let store = Store::open(&db).unwrap();
            assert!(store.pending_restore(&id).unwrap().is_none());
            let (requested, receipt) = store.restore_result(&id, "interrupted").unwrap().unwrap();
            assert_eq!(requested, target);
            assert_eq!(receipt.preserved, expected);
        }
    }

    #[test]
    fn reconciles_interrupted_checkpoint_publication_and_legacy_refs() {
        use std::process::Command;
        use vivarium_sys::worktree;

        struct Interrupted<'a> {
            row: CheckpointRow<'a>,
            before_publish: bool,
        }

        impl CheckpointRegistration for Interrupted<'_> {
            fn prepare(&self, minimum: u64, commit: &str) -> Result<u64, PlatformError> {
                let number = self.row.prepare(minimum, commit)?;
                if self.before_publish {
                    return Err(PlatformError::Other("crash before publication".into()));
                }
                Ok(number)
            }

            fn complete(&self, _: u64) -> Result<(), PlatformError> {
                Err(PlatformError::Other("crash after publication".into()))
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let git = |args: &[&str]| {
            Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .unwrap()
        };
        assert!(git(&["init", "-q"]).status.success());
        assert!(git(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.org",
            "commit",
            "-qm",
            "initial",
            "--allow-empty",
        ])
        .status
        .success());

        let db = root.join("db");
        let store = Store::open(&db).unwrap();
        let id = AgentId("checkpoint".into());
        let path = worktree::create(root, &id, &[]).unwrap();
        // A checkpoint from before this migration has no recorded OID.
        assert_eq!(worktree::snapshot(&path, &id, &[]).unwrap(), 1);
        store.snapshot(&id, 1, "legacy").unwrap();
        assert_eq!(worktree::snapshot(&path, &id, &[]).unwrap(), 2); // Legacy orphan.
                                                                     // Even a checkpoint-shaped name may refer to a user commit.
        assert!(
            git(&["update-ref", "refs/vivarium/checkpoint/cp-3", "HEAD"])
                .status
                .success()
        );
        assert!(git(&[
            "update-ref",
            "refs/tags/user",
            "refs/vivarium/checkpoint/cp-2"
        ])
        .status
        .success());
        assert!(git(&[
            "update-ref",
            "refs/vivarium/checkpoint/cp-99",
            "refs/vivarium/checkpoint/cp-1"
        ])
        .status
        .success());
        for before_publish in [true, false] {
            let registration = Interrupted {
                row: store.checkpoint_registration(&id),
                before_publish,
            };
            assert!(worktree::snapshot_registered(&path, &id, &[], &registration).is_err());
        }
        for cp in [100, 101] {
            assert!(!store.has_snapshot(&id, cp).unwrap());
        }
        // An existing complete row may have lost its ref.
        store.snapshot(&id, 6, "missing").unwrap();
        drop(store);

        let store = Store::open(&db).unwrap();
        worktree::reconcile_checkpoints(&path, &id, |refs| {
            store
                .reconcile_checkpoints(&id, refs)
                .map_err(|err| PlatformError::Other(err.to_string()))
        })
        .unwrap();
        for (cp, complete) in [
            (1, true),
            (2, false),
            (6, false),
            (99, false),
            (100, false),
            (101, true),
        ] {
            assert_eq!(store.has_snapshot(&id, cp).unwrap(), complete, "cp-{cp}");
        }
        assert!(
            git(&["show-ref", "--verify", "refs/vivarium/checkpoint/cp-2"])
                .status
                .success()
        );
        assert_eq!(
            git(&["rev-parse", "refs/vivarium/checkpoint/cp-99"]).stdout,
            git(&["rev-parse", "refs/vivarium/checkpoint/cp-1"]).stdout,
        );
        assert!(
            git(&["show-ref", "--verify", "refs/vivarium/checkpoint/cp-3"])
                .status
                .success()
        );
        assert!(git(&["show-ref", "--verify", "refs/tags/user"])
            .status
            .success());
        assert_eq!(
            worktree::snapshot_registered(&path, &id, &[], &store.checkpoint_registration(&id),)
                .unwrap(),
            102
        );

        let request_id = "restore-with-reserved-checkpoint";
        {
            let registration = Interrupted {
                row: store.restore_registration(&id, Some(request_id), 1),
                before_publish: true,
            };
            assert!(
                worktree::restore_registered(&path, &id, 1, &[], &registration, |_| {
                    panic!("restore journal must follow checkpoint publication")
                })
                .is_err()
            );
        }
        assert!(!store.has_snapshot(&id, 103).unwrap());
        assert!(store.pending_restore(&id).unwrap().is_none());
        drop(store);

        std::fs::write(path.join("added"), "staged after the reservation").unwrap();
        assert!(git(&["-C", path.to_str().unwrap(), "add", "added"])
            .status
            .success());
        std::fs::write(path.join("added"), "later unstaged edit").unwrap();

        let store = Store::open(&db).unwrap();
        let registration = store.restore_registration(&id, Some(request_id), 1);
        let outcome = worktree::restore_registered(&path, &id, 1, &[], &registration, |update| {
            store
                .journal_restore(&id, Some(request_id), 1, update)
                .map_err(|err| PlatformError::Other(err.to_string()))
        })
        .unwrap();
        assert_eq!(outcome.saved, 103);
        assert_eq!(outcome.preserved, [PathBuf::from("added")]);
        let staged = git(&["-C", path.to_str().unwrap(), "show", ":added"]);
        assert!(staged.status.success());
        assert_eq!(staged.stdout, b"staged after the reservation");
        assert!(store.has_snapshot(&id, 103).unwrap());
        assert!(!store.has_snapshot(&id, 104).unwrap());
        assert!(registration.reserved().unwrap().is_none());
    }

    #[test]
    fn prepared_worktree_requires_its_marker_after_reopening_the_database() {
        let directory = tempfile::tempdir().unwrap();
        let db = directory.path().join("db");
        let mut store = Store::open(&db).unwrap();
        let agent: Agent = serde_json::from_value(serde_json::json!({
            "id": "a3f2", "provider": "test-agent", "repo": directory.path(),
            "state": "Starting", "priority": "interactive", "estimate": 100, "memory_max": 100,
            "worktree": directory.path()
        }))
        .unwrap();
        assert!(!agent.worktree_setup_required);
        store.save(&agent, None).unwrap();
        store.prepare_launch(&agent.id, directory.path()).unwrap();
        drop(store);

        let agent = Store::open(&db).unwrap().agent(&agent.id).unwrap();
        assert!(agent.worktree_setup_required);
        assert_eq!(agent.worktree.as_deref(), Some(directory.path()));
    }

    #[test]
    fn run_expiry_counts_unfinished_launches_of_the_same_signature_and_binary() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(&directory.path().join("db")).unwrap();
        let binary = BinaryIdentity {
            path: "/bin/test-agent".into(),
            size: 12,
            mtime_secs: 1,
            mtime_nanos: 0,
            fingerprint: None,
        };
        let agent: Agent = serde_json::from_value(serde_json::json!({
            "id": "a3f2", "provider": "test-agent", "repo": directory.path(),
            "state": "Starting", "priority": "interactive", "estimate": 100, "memory_max": 100,
            "ownership": {
                "agent": "a3f2", "owner_token": "test", "tmux_session": "test",
                "tmux_socket": "test", "root_pid": 100, "root_start_ticks": 1,
                "cgroup": "/test", "worktree": directory.path()
            }
        }))
        .unwrap();
        let record = agent.ownership.as_ref().unwrap();
        store.save(&agent, None).unwrap();
        store
            .register_launch(record, "target", Some(&binary), None, true, None)
            .unwrap();
        let launch = store.agent(&agent.id).unwrap().launch.unwrap().seq;
        store
            .save_with_history(
                &agent,
                None,
                Some((
                    launch,
                    FinishedSample {
                        outcome: SampleOutcome::Limited,
                        peak: None,
                        cpu: None,
                        limit: Some(100),
                        finished_at: 100,
                    },
                )),
            )
            .unwrap();

        let changed_binary = BinaryIdentity {
            size: 13,
            ..binary.clone()
        };
        store
            .register_launch(record, "target", Some(&changed_binary), None, true, None)
            .unwrap();
        store
            .register_launch(record, "other-agent", Some(&binary), None, true, None)
            .unwrap();
        for later in 0..5 {
            let samples = store.bound_samples("target", &binary, 5).unwrap();
            assert_eq!(samples[0].later_launches, later);
            store
                .register_launch(record, "target", Some(&binary), None, true, None)
                .unwrap();
        }
        assert!(store
            .bound_samples("target", &binary, 5)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn migrates_existing_history_without_guessing_measurement_sources() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("db");
        let previous = Connection::open(&path).unwrap();
        previous
            .execute_batch(
                "CREATE TABLE history (
                    seq INTEGER PRIMARY KEY, signature TEXT NOT NULL,
                    peak_bytes INTEGER NOT NULL, cpu_usec INTEGER NOT NULL
                );
                INSERT INTO history (signature, peak_bytes, cpu_usec) VALUES ('build', 600, 95);
                INSERT INTO history (signature, peak_bytes, cpu_usec) VALUES ('build', 800, 96);
                CREATE TABLE agents (id TEXT PRIMARY KEY, record TEXT NOT NULL);
                INSERT INTO agents VALUES ('old', '{
                    \"id\":\"old\",\"provider\":\"codex\",\"repo\":\"/repo\",\"state\":\"Done\",
                    \"priority\":\"interactive\",\"estimate\":1500000000,\"memory_max\":3000000000
                }');",
            )
            .unwrap();
        let config = AdmissionConfig {
            estimate_gamma: 1.2,
            ..AdmissionConfig::default()
        };
        let legacy_peaks = previous
            .prepare("SELECT peak_bytes FROM history ORDER BY seq DESC LIMIT 100")
            .unwrap()
            .query_map([], |row| row.get::<_, u64>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        let before = config.estimate_bytes(quantile(&legacy_peaks, config.estimate_quantile));
        drop(previous);
        for _ in 0..2 {
            let store = Store::open(&path).unwrap();
            let samples = store.samples("build").unwrap();
            assert_eq!(samples[1].peak_bytes, 600);
            assert_eq!(samples[1].cpu_usec, 95);
            assert_eq!(samples[0].memory_source, UsageSource::Unknown);
            assert_eq!(samples[0].cpu_source, UsageSource::Unknown);
            assert_eq!(
                store
                    .0
                    .query_row(
                        "SELECT count(*) FROM history WHERE outcome = 'unknown'",
                        [],
                        |row| row.get::<_, u32>(0),
                    )
                    .unwrap(),
                2
            );
            let migrated_peaks = store.agent_peaks("new-key", "build").unwrap();
            assert_eq!(
                config.estimate_bytes(quantile(&migrated_peaks, config.estimate_quantile)),
                before
            );
            let legacy = store.agent(&AgentId("old".into())).unwrap();
            assert_eq!(legacy.resource_sources, ResourceSources::default());
            assert_eq!(legacy.memory_max, 3_000_000_000);
            assert_eq!(legacy.priority, Priority::Interactive);
            assert!(
                legacy.cpu_weight.is_none() && legacy.cpu_max.is_none() && legacy.launch.is_none()
            );
        }
    }

    #[test]
    fn sample_once_ignores_duplicate_history_records() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(&directory.path().join("db")).unwrap();
        let sample = Sample {
            peak_bytes: 600,
            cpu_usec: 95,
            memory_source: UsageSource::Cgroup,
            cpu_source: UsageSource::Cgroup,
        };
        store.sample_once("agent", &sample, "session-1").unwrap();
        store
            .sample_once(
                "agent",
                &Sample {
                    peak_bytes: 900,
                    ..sample.clone()
                },
                "session-1",
            )
            .unwrap();
        let records = store.samples("agent").unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].peak_bytes, 600);
    }

    #[test]
    fn outcome_migration_preserves_old_rows_and_reads_new_and_future_values() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("db");
        let previous = Store::open(&path).unwrap().0;
        previous
            .execute_batch(
                "DROP TABLE restore_operations; DROP TABLE restore_snapshots; DROP TABLE pending_history;",
            )
            .unwrap();
        previous.pragma_update(None, "user_version", 0).unwrap();
        let binary = BinaryIdentity {
            path: "/bin/test-agent".into(),
            size: 12,
            mtime_secs: 1,
            mtime_nanos: 0,
            fingerprint: None,
        };
        let identity = serde_json::to_string(&binary).unwrap();
        for outcome in ["clean", "limited", "evicted", "unknown"] {
            previous
                .execute(
                    "INSERT INTO agent_launches (signature, binary) VALUES ('target', ?1)",
                    [&identity],
                )
                .unwrap();
            previous
                .execute(
                    "INSERT INTO history (signature, peak_bytes, cpu_usec, outcome, launch_seq, finished_at)
                     VALUES ('target', 100, 10, ?1, ?2, 1)",
                    params![outcome, previous.last_insert_rowid()],
                )
                .unwrap();
        }
        drop(previous);
        let mut store = Store::open(&path).unwrap();
        assert_eq!(
            store
                .0
                .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                .unwrap(),
            11
        );
        let agent: Agent = serde_json::from_value(serde_json::json!({
            "id": "test", "provider": "test-agent", "repo": "/repo",
            "state": "Error", "priority": "interactive", "estimate": 100, "memory_max": 100
        }))
        .unwrap();
        for outcome in [SampleOutcome::OomKilled, SampleOutcome::Unknown] {
            store
                .0
                .execute(
                    "INSERT INTO agent_launches (signature, binary) VALUES ('target', ?1)",
                    [&identity],
                )
                .unwrap();
            let launch = store.0.last_insert_rowid();
            store
                .save_with_history(
                    &agent,
                    None,
                    Some((
                        launch,
                        FinishedSample {
                            outcome,
                            peak: Some(100),
                            cpu: None,
                            limit: Some(100),
                            finished_at: 2,
                        },
                    )),
                )
                .unwrap();
        }
        store
            .0
            .execute(
                "UPDATE history SET outcome = 'future' WHERE launch_seq = 6",
                [],
            )
            .unwrap();
        store.0.pragma_update(None, "user_version", 99).unwrap();
        drop(store);
        let store = Store::open(&path).unwrap();
        assert_eq!(
            store
                .bound_samples("target", &binary, 6)
                .unwrap()
                .into_iter()
                .map(|sample| sample.outcome)
                .collect::<Vec<_>>(),
            [
                SampleOutcome::Clean,
                SampleOutcome::Limited,
                SampleOutcome::Evicted,
                SampleOutcome::Unknown,
                SampleOutcome::OomKilled,
                SampleOutcome::Unknown,
            ]
        );
        assert_eq!(
            store
                .0
                .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
                .unwrap(),
            99
        );
    }

    fn reservation_store() -> (tempfile::TempDir, Store) {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(&directory.path().join("db")).unwrap();
        (directory, store)
    }

    fn new_reservation(id: &str, bytes: u64) -> NewReservation {
        NewReservation {
            id: Some(id.into()),
            reserved_bytes: bytes,
            ..NewReservation::default()
        }
    }

    #[test]
    fn migration7_preserves_v6_rows_and_reopen_is_idempotent() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("db");
        // Build a v6-shaped database the way Store::open leaves one at
        // version 6, minus the migration-7 tables, with v0.1 rows in it.
        let mut store = Store::open(&path).unwrap();
        let agent: Agent = serde_json::from_value(serde_json::json!({
            "id": "old-agent", "provider": "codex", "repo": "/repo",
            "state": "Done", "priority": "interactive", "estimate": 100, "memory_max": 200
        }))
        .unwrap();
        store.save(&agent, None).unwrap();
        store
            .sample_once(
                "sig",
                &Sample {
                    peak_bytes: 600,
                    cpu_usec: 95,
                    memory_source: UsageSource::Cgroup,
                    cpu_source: UsageSource::Cgroup,
                },
                "sample-1",
            )
            .unwrap();
        store
            .0
            .execute_batch("DROP TABLE reservations; DROP TABLE idempotency_keys;")
            .unwrap();
        store.0.pragma_update(None, "user_version", 6).unwrap();
        drop(store);

        for _ in 0..2 {
            let mut store = Store::open(&path).unwrap();
            let version: u32 = store
                .0
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .unwrap();
            assert_eq!(version, 11);
            // v0.1 rows are intact.
            assert_eq!(
                store.agent(&AgentId("old-agent".into())).unwrap().id.0,
                "old-agent"
            );
            assert_eq!(store.samples("sig").unwrap().len(), 1);
            // New tables exist and start empty.
            assert!(store.reservations().unwrap().is_empty());
            let idem: i64 = store
                .0
                .query_row("SELECT COUNT(*) FROM idempotency_keys", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(idem, 0);
            // And the new tables are usable after migration.
            let created = store
                .create_reservation(new_reservation("after-migration", 10), 100)
                .unwrap();
            assert_eq!(created.state, ReservationState::Queued);
            store.0.execute("DELETE FROM reservations", []).unwrap();
        }
    }

    #[test]
    fn migration8_backfills_terminal_fields_and_reopen_is_idempotent() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("db");
        // Build a v7-shaped database: a v0.1 agent row carrying an
        // ownership record, plus one agent with no ownership at all.
        let mut store = Store::open(&path).unwrap();
        let owned: Agent = serde_json::from_value(serde_json::json!({
            "id": "owned-agent", "provider": "codex", "repo": "/repo",
            "state": "Done", "priority": "interactive", "estimate": 100, "memory_max": 200,
            "ownership": {
                "agent": "owned-agent", "owner_token": "tok-1",
                "tmux_socket": "/sock", "tmux_session": "$1",
                "root_pid": 4242, "root_start_ticks": 98765,
                "cgroup": "system.slice/agent-owned-agent.scope/workload/pane",
                "worktree": "/wt"
            },
            "launch": {"seq": 17, "scoped": true, "start_events": null}
        }))
        .unwrap();
        let plain: Agent = serde_json::from_value(serde_json::json!({
            "id": "plain-agent", "provider": "codex", "repo": "/repo",
            "state": "Done", "priority": "interactive", "estimate": 100, "memory_max": 200
        }))
        .unwrap();
        store.save(&owned, None).unwrap();
        store.save(&plain, None).unwrap();
        store.0.execute("DROP TABLE agent_ownership", []).unwrap();
        store.0.pragma_update(None, "user_version", 7).unwrap();
        drop(store);

        for _ in 0..2 {
            let store = Store::open(&path).unwrap();
            let version: u32 = store
                .0
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .unwrap();
            assert_eq!(version, 11);
            let fields = store
                .ownership_fields(&AgentId("owned-agent".into()))
                .unwrap()
                .expect("migrated ownership row");
            assert_eq!(fields.generation, 17);
            assert_eq!(fields.placement, "standalone");
            assert_eq!(fields.launch, "terminal");
            assert_eq!(fields.leg, "terminal");
            // New identity fields are unknown for migrated rows.
            assert_eq!(fields.owner_nonce, None);
            assert_eq!(fields.boot_id, None);
            assert_eq!(fields.cgroup_inode, None);
            assert_eq!(fields.host_cgroup, None);
            // Identity the v0.1 record already had is carried over.
            assert_eq!(fields.root_pid, Some(4242));
            assert_eq!(fields.root_start_ticks, Some(98765));
            assert_eq!(
                fields.cgroup.as_deref(),
                Some("system.slice/agent-owned-agent.scope/workload/pane")
            );
            // No ownership record -> no v0.2 row.
            assert!(store
                .ownership_fields(&AgentId("plain-agent".into()))
                .unwrap()
                .is_none());
        }
    }

    #[test]
    fn ownership_fields_round_trip_through_register_launch() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(&directory.path().join("db")).unwrap();
        let agent: Agent = serde_json::from_value(serde_json::json!({
            "id": "roundtrip", "provider": "test-agent", "repo": directory.path(),
            "state": "Starting", "priority": "interactive", "estimate": 100, "memory_max": 100,
            "worktree": directory.path()
        }))
        .unwrap();
        store.save(&agent, None).unwrap();
        let record = OwnershipRecord {
            agent: AgentId("roundtrip".into()),
            owner_token: "nonce-tok".into(),
            tmux_socket: "/sock".into(),
            tmux_session: "$3".into(),
            root_pid: 777,
            root_start_ticks: 31337,
            cgroup: "system.slice/agent-roundtrip.scope/workload/pane".into(),
            worktree: directory.path().to_path_buf(),
        };
        store
            .register_launch(&record, "target", None, None, true, None)
            .unwrap();
        let seq = store.agent(&record.agent).unwrap().launch.unwrap().seq;
        let fields = store.ownership_fields(&record.agent).unwrap().unwrap();
        assert_eq!(fields.generation, seq);
        assert_eq!(fields.placement, "standalone");
        assert_eq!(fields.launch, "terminal");
        assert_eq!(fields.leg, "terminal");
        assert_eq!(fields.owner_nonce.as_deref(), Some("nonce-tok"));
        assert_eq!(fields.boot_id, None);
        assert_eq!(fields.cgroup_inode, None);

        // The launcher fills in what it knows; unknowns never clear it.
        store
            .fill_ownership_identity(&record.agent, Some("boot-xyz"), Some(123456))
            .unwrap();
        store
            .fill_ownership_identity(&record.agent, None, None)
            .unwrap();
        let fields = store.ownership_fields(&record.agent).unwrap().unwrap();
        assert_eq!(fields.boot_id.as_deref(), Some("boot-xyz"));
        assert_eq!(fields.cgroup_inode, Some(123456));
        assert_eq!(fields.host_cgroup, None);
    }

    #[test]
    fn in_place_ownership_round_trip_and_listing() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(&directory.path().join("db")).unwrap();
        let agent = AgentId("a1b2c3".into());
        store
            .record_in_place_ownership(
                &agent,
                3,
                "nonce-hex",
                "boot-1",
                4242,
                99,
                "/user.slice/user-1000.slice/vivarium.slice/agent-a1b2c3.scope",
                "codex",
                "sig-a1b2c3",
            )
            .unwrap();
        let fields = store.ownership_fields(&agent).unwrap().unwrap();
        assert_eq!(fields.generation, 3);
        assert_eq!(fields.placement, "standalone");
        assert_eq!(fields.launch, "in_place_exec");
        assert_eq!(fields.leg, "in_place");
        assert_eq!(fields.owner_nonce.as_deref(), Some("nonce-hex"));
        assert_eq!(fields.boot_id.as_deref(), Some("boot-1"));
        assert_eq!(fields.cgroup_inode, None);
        assert_eq!(fields.root_pid, Some(4242));
        assert_eq!(fields.root_start_ticks, Some(99));
        assert_eq!(
            fields.cgroup.as_deref(),
            Some("/user.slice/user-1000.slice/vivarium.slice/agent-a1b2c3.scope")
        );
        let listed = store.in_place_ownerships().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].agent, agent);
        // Terminal rows never appear in the InPlace listing.
        store
            .fill_in_place_cgroup(
                &agent,
                "/user.slice/user-1000.slice/vivarium.slice/agent-a1b2c3.scope",
                777,
            )
            .unwrap();
        let fields = store.ownership_fields(&agent).unwrap().unwrap();
        assert_eq!(fields.cgroup_inode, Some(777));
    }

    #[test]
    fn supervised_ownership_and_spawn_exit_round_trip() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(&directory.path().join("db")).unwrap();
        let agent = AgentId("b2c3d4".into());
        store
            .record_supervised_ownership(
                &agent,
                5,
                "nonce-sup",
                "boot-9",
                5150,
                1234,
                "/user.slice/user-1000.slice/vvtest-x.slice/agent-b2c3d4.scope",
                Some(31337),
                "codex",
                "sig-b2c3d4",
            )
            .unwrap();
        let fields = store.ownership_fields(&agent).unwrap().unwrap();
        assert_eq!(fields.launch, "daemon_spawn");
        assert_eq!(fields.leg, "supervised");
        assert_eq!(fields.provider.as_deref(), Some("codex"));
        assert_eq!(fields.signature.as_deref(), Some("sig-b2c3d4"));
        assert_eq!(fields.root_pid, Some(5150));
        assert_eq!(fields.root_start_ticks, Some(1234));
        assert_eq!(fields.cgroup_inode, Some(31337));
        let listed = store.supervised_ownerships().unwrap();
        assert_eq!(listed, vec![fields]);
        assert!(store.in_place_ownerships().unwrap().is_empty());

        assert_eq!(store.spawn_exit("spawn-b2c3d4").unwrap(), None);
        store
            .record_spawn_exit("spawn-b2c3d4", Some(7), None, 7 << 8)
            .unwrap();
        // First delivery wins; a duplicate never rewrites history.
        store
            .record_spawn_exit("spawn-b2c3d4", Some(0), None, 0)
            .unwrap();
        assert_eq!(
            store.spawn_exit("spawn-b2c3d4").unwrap(),
            Some((Some(7), None, 7 << 8))
        );
    }

    #[test]
    fn lease_tokens_are_stored_hashed_and_legacy_rows_rehashed() {
        // M-9: only the SHA-256 digest is stored; claim compares
        // digests; legacy plaintext rows are rehashed on open.
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // FIPS 180-4 vectors beyond one block: empty input, the 448-bit
        // two-block message, and a multi-block input with a length that
        // is not a multiple of the block size.
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        assert_eq!(
            sha256_hex(&[b'a'; 1000]),
            "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3"
        );
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("db");
        {
            let mut store = Store::open(&path).unwrap();
            let mut record = new_reservation("hashed", 100);
            record.lease_token_hash = Some("plain-token-123".into());
            let created = store.create_reservation(record, 1000).unwrap();
            assert_eq!(
                created.lease_token_hash.as_deref(),
                Some(hash_lease_token("plain-token-123").as_str())
            );
            assert_ne!(created.lease_token_hash.as_deref(), Some("plain-token-123"));
            let fitted = store
                .fit_reservation("hashed", Some(created.generation), 1001)
                .unwrap();
            assert!(store
                .claim_reservation("hashed", Some("wrong"), Some(fitted.generation), 1002)
                .is_err());
            store
                .claim_reservation(
                    "hashed",
                    Some("plain-token-123"),
                    Some(fitted.generation),
                    1003,
                )
                .unwrap();
        }
        // Legacy plaintext row inserted directly (pre-M-9 shape) is
        // rehashed on reopen and still claims with the plaintext.
        {
            let db = rusqlite::Connection::open(&path).unwrap();
            db.execute(
                "INSERT INTO reservations (id, generation, state, reserved_bytes, lease_token_hash, ttl_s, expires_at, idempotency_key, params_hash, created_at, updated_at, diagnostic)
                 VALUES ('legacy', 1, 'reserved', 100, 'legacy-token', 60, NULL, NULL, 'h', 1000, 1000, NULL)",
                [],
            )
            .unwrap();
        }
        let mut store = Store::open(&path).unwrap();
        let legacy = store.reservation("legacy").unwrap().unwrap();
        assert_eq!(
            legacy.lease_token_hash.as_deref(),
            Some(hash_lease_token("legacy-token").as_str())
        );
        store
            .claim_reservation(
                "legacy",
                Some("legacy-token"),
                Some(legacy.generation),
                2000,
            )
            .unwrap();
    }

    #[test]
    fn terminal_exec_data_pruned_only_past_retention() {
        // E2-R1/B4: spawn_exits + terminal exec/spawn reservation and
        // ownership rows are pruned only once terminal AND past the
        // 24 h retention; fresh terminals and live rows survive.
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::open(&directory.path().join("db")).unwrap();
        let now = 2_000_000_000i64;
        let old = now - IDEMPOTENCY_RETENTION_S - 10;
        let make_terminal =
            |store: &mut Store, id: &str, agent: &str, updated: i64, spawn: bool| {
                let mut record = new_reservation(id, 100);
                record.reserved_bytes = 100;
                store.create_reservation(record, updated).unwrap();
                store
                    .0
                    .execute(
                        "UPDATE reservations SET state = 'released', updated_at = ?2 WHERE id = ?1",
                        params![id, updated],
                    )
                    .unwrap();
                if spawn {
                    store
                        .record_supervised_ownership(
                            &AgentId(agent.into()),
                            1,
                            "nonce",
                            "boot",
                            42,
                            7,
                            "/user.slice/x.scope",
                            None,
                            "codex",
                            "sig",
                        )
                        .unwrap();
                    store.record_spawn_exit(id, Some(3), None, 3 << 8).unwrap();
                } else {
                    store
                        .record_in_place_ownership(
                            &AgentId(agent.into()),
                            1,
                            "nonce",
                            "boot",
                            42,
                            7,
                            "/user.slice/x.scope",
                            "codex",
                            "sig",
                        )
                        .unwrap();
                }
            };
        make_terminal(&mut store, "exec-old1", "old1", old, false);
        make_terminal(&mut store, "spawn-old2", "old2", old, true);
        make_terminal(&mut store, "exec-fresh", "fresh", now, false);
        // Live (non-terminal) old reservation must survive.
        let mut live = new_reservation("exec-live", 100);
        live.reserved_bytes = 100;
        store.create_reservation(live, old).unwrap();

        let removed = store.prune_terminal_exec_data(now).unwrap();
        assert_eq!(removed, 2, "old terminal exec+spawn reservations pruned");
        assert!(store.reservation("exec-old1").unwrap().is_none());
        assert!(store.reservation("spawn-old2").unwrap().is_none());
        assert!(
            store.spawn_exit("spawn-old2").unwrap().is_none(),
            "spawn exit pruned with its reservation"
        );
        assert!(
            store.reservation("exec-fresh").unwrap().is_some(),
            "fresh terminal kept"
        );
        assert!(
            store.reservation("exec-live").unwrap().is_some(),
            "live kept"
        );
        assert!(store
            .ownership_fields(&AgentId("old1".into()))
            .unwrap()
            .is_none());
        assert!(store
            .ownership_fields(&AgentId("fresh".into()))
            .unwrap()
            .is_some());
        // Idempotent: a second prune removes nothing more.
        assert_eq!(store.prune_terminal_exec_data(now).unwrap(), 0);
    }

    #[test]
    fn reservation_params_hash_matches_known_fnv_vector() {
        // DB-persisted values must not change when the loop moved
        // to vivarium_core::history::fnv1a64 (FNV-1a 64 of "1000:60").
        assert_eq!(reservation_params_hash(1000, 60), "025a62208d22597c");
    }

    #[test]
    fn create_lands_queued_with_clamped_ttl_and_random_ids() {
        let (_directory, mut store) = reservation_store();
        let record = store
            .create_reservation(new_reservation("r1", 100), 1000)
            .unwrap();
        assert_eq!(record.state, ReservationState::Queued);
        assert_eq!(record.generation, 1);
        assert_eq!(record.ttl_s, 60);
        assert_eq!(record.expires_at, None);
        assert_eq!(record.created_at, 1000);

        let clamped = store
            .create_reservation(
                NewReservation {
                    ttl_s: Some(99_999),
                    ..new_reservation("r2", 100)
                },
                1000,
            )
            .unwrap();
        assert_eq!(clamped.ttl_s, RESERVATION_TTL_MAX_S);

        let random = store
            .create_reservation(
                NewReservation {
                    reserved_bytes: 5,
                    ..NewReservation::default()
                },
                1000,
            )
            .unwrap();
        assert_eq!(random.id.len(), 32);
        assert_ne!(random.id, "r1");
        let reread = store.reservation(&random.id).unwrap().unwrap();
        assert_eq!(reread, random);
    }

    #[test]
    fn every_frozen_transition_is_persisted_or_refused_by_the_store() {
        let (_directory, mut store) = reservation_store();
        for from in ReservationState::ALL {
            for event in ReservationEvent::ALL {
                let id = format!("seed-{from:?}-{event:?}");
                store
                    .0
                    .execute(
                        "INSERT INTO reservations (id, generation, state, reserved_bytes,
                             lease_token_hash, ttl_s, expires_at, idempotency_key, params_hash,
                             created_at, updated_at, diagnostic)
                         VALUES (?1, 5, ?2, 100, NULL, 60, NULL, NULL, NULL, 10, 10, NULL)",
                        params![id, from.as_str()],
                    )
                    .unwrap();
                let expected = reservation_transition(from, event);
                let result = store.transition_reservation(&id, event, Some(5), 20, None);
                let persisted = store.reservation(&id).unwrap().unwrap();
                match expected {
                    Ok(next) => {
                        let record = result.unwrap();
                        assert_eq!(record.state, next, "{from:?} --{event:?}");
                        assert_eq!(persisted.state, next, "{from:?} --{event:?}");
                        assert_eq!(persisted.generation, 6, "{from:?} --{event:?}");
                        assert_eq!(persisted.updated_at, 20);
                        if next == ReservationState::Reserved {
                            assert_eq!(persisted.expires_at, Some(20 + 60));
                        }
                    }
                    Err(_) => {
                        assert!(
                            matches!(
                                result,
                                Err(ReservationError::InvalidTransition(error))
                                    if error.from == from && error.event == event
                            ),
                            "{from:?} --{event:?}: {result:?}"
                        );
                        assert_eq!(persisted.state, from, "{from:?} --{event:?}");
                        assert_eq!(persisted.generation, 5, "{from:?} --{event:?}");
                    }
                }
                store
                    .0
                    .execute("DELETE FROM reservations WHERE id = ?1", [&id])
                    .unwrap();
            }
        }
    }

    #[test]
    fn lifecycle_lease_claim_activate_and_duplicate_completion() {
        let (_directory, mut store) = reservation_store();
        let created = store
            .create_reservation(
                NewReservation {
                    lease_token_hash: Some("lease-hash".into()),
                    ..new_reservation("life", 500)
                },
                100,
            )
            .unwrap();
        let reserved = store
            .fit_reservation("life", Some(created.generation), 110)
            .unwrap();
        assert_eq!(reserved.state, ReservationState::Reserved);
        assert_eq!(reserved.expires_at, Some(110 + 60));

        // Wrong lease is refused and changes nothing.
        let denied = store.claim_reservation("life", Some("wrong"), Some(reserved.generation), 120);
        assert!(matches!(denied, Err(ReservationError::LeaseMismatch(_))));
        assert_eq!(
            store.reservation("life").unwrap().unwrap().state,
            ReservationState::Reserved
        );

        let starting = store
            .claim_reservation("life", Some("lease-hash"), Some(reserved.generation), 120)
            .unwrap();
        assert_eq!(starting.state, ReservationState::Starting);
        // No second reservation row was created by the claim.
        assert_eq!(store.reservations().unwrap().len(), 1);

        let active = store
            .activate_reservation("life", Some(starting.generation), 130)
            .unwrap();
        assert_eq!(active.state, ReservationState::Active);

        let released = store
            .release_reservation("life", Some(active.generation), 140)
            .unwrap();
        assert_eq!(released.state, ReservationState::Released);
        assert_eq!(released.expires_at, None);
        let generation = released.generation;

        // Duplicate completion: second release is a no-op + diagnostic.
        let again = store
            .release_reservation("life", Some(generation), 150)
            .unwrap();
        assert_eq!(again.state, ReservationState::Released);
        assert_eq!(again.generation, generation);
        assert_eq!(again.diagnostic.as_deref(), Some("duplicate_release"));
        let third = store.release_reservation("life", None, 160).unwrap();
        assert_eq!(third.generation, generation);
    }

    #[test]
    fn stale_generation_completions_are_discarded() {
        let (_directory, mut store) = reservation_store();
        let created = store
            .create_reservation(new_reservation("stale", 10), 0)
            .unwrap();
        let reserved = store.fit_reservation("stale", Some(1), 1).unwrap();
        for result in [
            store.claim_reservation("stale", None, Some(created.generation), 2),
            store.release_reservation("stale", Some(created.generation), 2),
            store.cancel_reservation("stale", Some(99), 2),
        ] {
            assert!(
                matches!(result, Err(ReservationError::StaleGeneration { .. })),
                "{result:?}"
            );
        }
        let persisted = store.reservation("stale").unwrap().unwrap();
        assert_eq!(persisted.state, ReservationState::Reserved);
        assert_eq!(persisted.generation, reserved.generation);
    }

    #[test]
    fn ttl_expires_reserved_but_never_active() {
        let (_directory, mut store) = reservation_store();
        store
            .create_reservation(new_reservation("ttl", 10), 0)
            .unwrap();
        let reserved = store.fit_reservation("ttl", None, 100).unwrap();
        assert_eq!(reserved.expires_at, Some(160));
        // Not yet expired.
        assert!(store.expire_reservations(159).unwrap().is_empty());
        assert!(matches!(
            store.expire_reservation("ttl", None, 159),
            Err(ReservationError::Invalid(_))
        ));
        let expired = store.expire_reservations(160).unwrap();
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].state, ReservationState::Expired);
        assert_eq!(expired[0].expires_at, None);

        // An Active reservation outlives its original expiry untouched.
        store
            .create_reservation(new_reservation("live", 10), 0)
            .unwrap();
        store.fit_reservation("live", None, 100).unwrap();
        store.claim_reservation("live", None, None, 110).unwrap();
        store.activate_reservation("live", None, 120).unwrap();
        assert!(store.expire_reservations(10_000).unwrap().is_empty());
        assert_eq!(
            store.reservation("live").unwrap().unwrap().state,
            ReservationState::Active
        );
        assert!(matches!(
            store.expire_reservation("live", None, 10_000),
            Err(ReservationError::InvalidTransition(_))
        ));
    }

    #[test]
    fn cancel_and_evict_paths_follow_the_machine() {
        let (_directory, mut store) = reservation_store();
        store
            .create_reservation(new_reservation("c1", 10), 0)
            .unwrap();
        store.fit_reservation("c1", None, 1).unwrap();
        let cancelled = store.cancel_reservation("c1", None, 2).unwrap();
        assert_eq!(cancelled.state, ReservationState::Released);

        store
            .create_reservation(new_reservation("c2", 10), 0)
            .unwrap();
        store.fit_reservation("c2", None, 1).unwrap();
        store.claim_reservation("c2", None, None, 2).unwrap();
        store.activate_reservation("c2", None, 3).unwrap();
        let evicted = store.evict_reservation("c2", None, 4).unwrap();
        assert_eq!(evicted.state, ReservationState::Evicted);
        // Evicted cannot be released directly; it requeues first.
        assert!(store.release_reservation("c2", None, 5).is_err());
        let queued = store.requeue_reservation("c2", None, 6).unwrap();
        assert_eq!(queued.state, ReservationState::Queued);
    }

    #[test]
    fn capacity_policy_wait_reject_and_restore() {
        let (_directory, mut store) = reservation_store();
        // Tightest budget is T_eff - H = 85 with nothing running.
        let created = store
            .create_reservation(new_reservation("cap", 90), 0)
            .unwrap();
        let unchanged = store
            .apply_capacity_policy(&created, 200, CapacityLostPolicy::Wait, 1, "diag".into())
            .unwrap();
        assert!(unchanged.is_none());

        let lost = store
            .apply_capacity_policy(
                &created,
                85,
                CapacityLostPolicy::Wait,
                2,
                "capacity_lost: tightest".into(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(lost.state, ReservationState::CapacityLost);
        assert_eq!(lost.diagnostic.as_deref(), Some("capacity_lost: tightest"));
        assert_eq!(lost.generation, created.generation + 1);

        // Still lost under wait: no transition.
        assert!(store
            .apply_capacity_policy(&lost, 85, CapacityLostPolicy::Wait, 3, "diag".into())
            .unwrap()
            .is_none());

        // Capacity returns: back to Queued, diagnostic cleared.
        let restored = store
            .apply_capacity_policy(&lost, 1000, CapacityLostPolicy::Wait, 4, "diag".into())
            .unwrap()
            .unwrap();
        assert_eq!(restored.state, ReservationState::Queued);
        assert_eq!(restored.diagnostic, None);

        // Reject: Queued -> CapacityLost -> Rejected.
        let created = store
            .create_reservation(new_reservation("cap2", 90), 0)
            .unwrap();
        let rejected = store
            .apply_capacity_policy(
                &created,
                85,
                CapacityLostPolicy::Reject,
                5,
                "too big".into(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(rejected.state, ReservationState::Rejected);
        assert_eq!(rejected.generation, created.generation + 2);
        assert_eq!(rejected.expires_at, None);
    }

    #[test]
    fn idempotency_replay_conflict_and_pruning() {
        let (_directory, mut store) = reservation_store();
        let first = store
            .create_reservation(
                NewReservation {
                    idempotency_key: Some("key-1".into()),
                    ..new_reservation("idem-base", 100)
                },
                1000,
            )
            .unwrap();
        // Same key + same params replays the stored response (same id),
        // even though the caller passed a different would-be id.
        let replay = store
            .create_reservation(
                NewReservation {
                    idempotency_key: Some("key-1".into()),
                    ..new_reservation("idem-other", 100)
                },
                2000,
            )
            .unwrap();
        assert_eq!(replay.id, first.id);
        assert_eq!(store.reservations().unwrap().len(), 1);

        // Same key + different params is an error and creates nothing.
        let conflict = store.create_reservation(
            NewReservation {
                idempotency_key: Some("key-1".into()),
                ..new_reservation("idem-conflict", 200)
            },
            3000,
        );
        assert!(matches!(
            conflict,
            Err(ReservationError::IdempotencyConflict(_))
        ));
        assert_eq!(store.reservations().unwrap().len(), 1);

        // Standalone store/replay/conflict surface.
        store.idempotency_store("key-2", "h1", "{}", 1000).unwrap();
        store.idempotency_store("key-2", "h1", "{}", 1001).unwrap();
        assert!(matches!(
            store.idempotency_store("key-2", "h2", "{}", 1002),
            Err(ReservationError::IdempotencyConflict(_))
        ));
        assert_eq!(
            store.idempotency_replay("key-2").unwrap(),
            Some(("h1".into(), "{}".into()))
        );

        // Pruning: only rows strictly older than 24 h are removed.
        let cutoff = 1000 + IDEMPOTENCY_RETENTION_S;
        assert_eq!(store.prune_idempotency_keys(cutoff).unwrap(), 0);
        assert_eq!(store.prune_idempotency_keys(cutoff + 1).unwrap(), 2);
        assert_eq!(store.idempotency_replay("key-1").unwrap(), None);

        // Creation also prunes expired keys before inserting.
        store.idempotency_store("stale", "h", "{}", 0).unwrap();
        store
            .create_reservation(
                NewReservation {
                    idempotency_key: Some("fresh".into()),
                    ..new_reservation("after-prune", 1)
                },
                IDEMPOTENCY_RETENTION_S + 1,
            )
            .unwrap();
        assert_eq!(store.idempotency_replay("stale").unwrap(), None);
        assert!(store.idempotency_replay("fresh").unwrap().is_some());
    }

    #[test]
    fn bad_rows_are_diagnostics_not_panics() {
        let (_directory, mut store) = reservation_store();
        store
            .0
            .execute(
                "INSERT INTO reservations (id, generation, state, reserved_bytes, ttl_s,
                     created_at, updated_at) VALUES ('bogus', 1, 'not_a_state', 10, 60, 0, 0)",
                [],
            )
            .unwrap();
        let error = store.reservation("bogus").unwrap_err().to_string();
        assert!(error.contains("unknown reservation state"), "{error}");
        store
            .0
            .execute(
                "INSERT INTO reservations (id, generation, state, reserved_bytes, ttl_s,
                     created_at, updated_at) VALUES ('neg', 1, 'queued', -5, 60, 0, 0)",
                [],
            )
            .unwrap();
        let error = store.reservation("neg").unwrap_err().to_string();
        assert!(error.contains("negative reserved_bytes"), "{error}");
        assert!(matches!(
            store.fit_reservation("bogus", None, 0),
            Err(ReservationError::Invalid(_))
        ));
    }

    #[test]
    fn concurrent_fit_and_cancel_exactly_one_wins() {
        use std::sync::Barrier;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("db");
        let mut seed = Store::open(&path).unwrap();
        seed.create_reservation(new_reservation("race", 100), 0)
            .unwrap();
        drop(seed);

        let barrier = Barrier::new(2);
        let fit_path = path.clone();
        let cancel_path = path.clone();
        std::thread::scope(|scope| {
            let fits = scope.spawn(|| {
                let mut store = Store::open(&fit_path).unwrap();
                barrier.wait();
                store.fit_reservation("race", Some(1), 10)
            });
            let cancels = scope.spawn(|| {
                let mut store = Store::open(&cancel_path).unwrap();
                barrier.wait();
                store.cancel_reservation("race", Some(1), 10)
            });
            let fit = fits.join().unwrap();
            let cancel = cancels.join().unwrap();
            let wins = usize::from(fit.is_ok()) + usize::from(cancel.is_ok());
            assert_eq!(wins, 1, "fit={fit:?} cancel={cancel:?}");
        });

        let store = Store::open(&path).unwrap();
        let persisted = store.reservation("race").unwrap().unwrap();
        assert_eq!(persisted.generation, 2);
        assert!(matches!(
            persisted.state,
            ReservationState::Reserved | ReservationState::Released
        ));
    }

    #[test]
    fn crash_mid_transaction_keeps_the_last_committed_state() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("db");
        {
            let mut store = Store::open(&path).unwrap();
            store
                .create_reservation(new_reservation("crash", 100), 0)
                .unwrap();
            store.fit_reservation("crash", None, 10).unwrap();
            // Simulate a crash after an uncommitted write: the transaction
            // is dropped without commit and the store with it.
            let tx = store.0.unchecked_transaction().unwrap();
            tx.execute(
                "UPDATE reservations SET state = 'released', generation = 99 WHERE id = 'crash'",
                [],
            )
            .unwrap();
            drop(tx);
        }
        let mut store = Store::open(&path).unwrap();
        let persisted = store.reservation("crash").unwrap().unwrap();
        assert_eq!(persisted.state, ReservationState::Reserved);
        assert_eq!(persisted.generation, 2);
        assert_eq!(persisted.expires_at, Some(70));

        // A committed transition survives a clean reopen, no leaked R
        // beyond the persisted reservation itself.
        store.cancel_reservation("crash", None, 20).unwrap();
        drop(store);
        let store = Store::open(&path).unwrap();
        let persisted = store.reservation("crash").unwrap().unwrap();
        assert_eq!(persisted.state, ReservationState::Released);
        assert_eq!(persisted.expires_at, None);
    }
}
