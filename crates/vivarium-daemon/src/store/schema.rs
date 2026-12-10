//! DB creation + versioned migrations (schema evolution only).

use std::path::Path;

use anyhow::Result;
use rusqlite::{Connection, params};

use super::{Store, hash_lease_token};

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let db = Connection::open(path)?;
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
             PRAGMA busy_timeout = 5000;
             CREATE TABLE IF NOT EXISTS agents (
                 id TEXT PRIMARY KEY,
                 record TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS events (
                 seq INTEGER PRIMARY KEY AUTOINCREMENT,
                 json TEXT NOT NULL
             );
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
                 finished_at INTEGER,
                 sample_id TEXT
             );
             CREATE INDEX IF NOT EXISTS history_signature ON history (signature, seq);
             CREATE TABLE IF NOT EXISTS agent_launches (
                 seq INTEGER PRIMARY KEY,
                 signature TEXT NOT NULL,
                 binary TEXT,
                 manual_max TEXT
             );
             CREATE INDEX IF NOT EXISTS launches_command ON agent_launches (signature, binary, seq);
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
             );",
        )?;
        // The two parent schemas added different history columns independently
        // of user_version, so either can need this repair at any version.
        for (column, definition) in [
            ("memory_source", "TEXT NOT NULL DEFAULT 'unknown'"),
            ("cpu_source", "TEXT NOT NULL DEFAULT 'unknown'"),
            ("outcome", "TEXT NOT NULL DEFAULT 'unknown'"),
            ("launch_seq", "INTEGER"),
            ("memory_limit", "TEXT"),
            ("finished_at", "INTEGER"),
            ("sample_id", "TEXT"),
        ] {
            if !db.query_row(
                "SELECT EXISTS (SELECT 1 FROM pragma_table_info('history') WHERE name = ?1)",
                [column],
                |row| row.get::<_, bool>(0),
            )? {
                db.execute(
                    &format!("ALTER TABLE history ADD COLUMN {column} {definition}"),
                    [],
                )?;
            }
        }
        db.execute_batch(
            "CREATE UNIQUE INDEX IF NOT EXISTS history_sample_id
             ON history (sample_id) WHERE sample_id IS NOT NULL;",
        )?;
        // Version 1 adds oom_killed to the existing open TEXT domain and
        // exposes the outcome in the agent JSON. Older records need no rewrite.
        let version = db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?;
        if version < 2 {
            let tx = db.unchecked_transaction()?;
            for (column, definition) in [
                ("oid", "TEXT"),
                ("status", "TEXT NOT NULL DEFAULT 'complete'"),
            ] {
                if !tx.query_row(
                    "SELECT EXISTS (SELECT 1 FROM pragma_table_info('snapshots') WHERE name = ?1)",
                    [column],
                    |row| row.get::<_, bool>(0),
                )? {
                    tx.execute(
                        &format!("ALTER TABLE snapshots ADD COLUMN {column} {definition}"),
                        [],
                    )?;
                }
            }
            tx.pragma_update(None, "user_version", 2)?;
            tx.commit()?;
        }
        if version < 3 {
            let tx = db.unchecked_transaction()?;
            tx.execute_batch(
                "CREATE TABLE restore_operations (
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
                 CREATE UNIQUE INDEX restore_pending ON restore_operations (agent) WHERE NOT complete;",
            )?;
            tx.pragma_update(None, "user_version", 3)?;
            tx.commit()?;
        }
        if version < 4 {
            let tx = db.unchecked_transaction()?;
            tx.execute_batch(
                "ALTER TABLE restore_operations ADD COLUMN completion_seq INTEGER;
                 UPDATE restore_operations SET completion_seq = seq WHERE complete;",
            )?;
            tx.pragma_update(None, "user_version", 4)?;
            tx.commit()?;
        }
        if version < 5 {
            let tx = db.unchecked_transaction()?;
            tx.execute_batch(
                "ALTER TABLE restore_operations ADD COLUMN after_index TEXT;
                 ALTER TABLE restore_operations ADD COLUMN preserved TEXT;
                 CREATE TABLE restore_snapshots (
                     agent TEXT NOT NULL,
                     request_id TEXT NOT NULL,
                     target INTEGER NOT NULL,
                     saved INTEGER NOT NULL,
                     PRIMARY KEY (agent, request_id)
                 );",
            )?;
            tx.pragma_update(None, "user_version", 5)?;
            tx.commit()?;
        }
        if version < 6 {
            let tx = db.unchecked_transaction()?;
            tx.execute_batch(
                "CREATE TABLE pending_history (
                     launch_seq INTEGER PRIMARY KEY,
                     sample TEXT NOT NULL
                 );",
            )?;
            tx.pragma_update(None, "user_version", 6)?;
            tx.commit()?;
        }
        // v0.2 Phase 1 (A): persisted reservations and idempotency keys.
        // IF NOT EXISTS keeps a reset user_version with the tables already
        // present (see the outcome migration test) from failing to reopen.
        if version < 7 {
            let tx = db.unchecked_transaction()?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS reservations (
                     id TEXT PRIMARY KEY,
                     generation INTEGER NOT NULL,
                     state TEXT NOT NULL,
                     reserved_bytes INTEGER NOT NULL,
                     lease_token_hash TEXT,
                     ttl_s INTEGER NOT NULL,
                     expires_at INTEGER NULL,
                     idempotency_key TEXT NULL,
                     params_hash TEXT NULL,
                     created_at INTEGER NOT NULL,
                     updated_at INTEGER NOT NULL,
                     diagnostic TEXT NULL
                 );
                 CREATE INDEX IF NOT EXISTS reservations_state_expires
                     ON reservations (state, expires_at);
                 CREATE TABLE IF NOT EXISTS idempotency_keys (
                     key TEXT PRIMARY KEY,
                     params_hash TEXT NOT NULL,
                     response_json TEXT NOT NULL,
                     created_at INTEGER NOT NULL
                 );",
            )?;
            tx.pragma_update(None, "user_version", 7)?;
            tx.commit()?;
        }
        // v0.2 Phase 1 (B): persisted v0.2 ownership fields (ARCH §3).
        // Existing rows become standalone/terminal/terminal with the new
        // identity fields NULL (unknown -> v0.1 triple-match rule). The
        // backfill carries only the identity the v0.1 record already had
        // (root pid/ticks, cgroup path, launch generation); generation is
        // the launch seq when one was persisted, else 0. IF NOT EXISTS /
        // INSERT OR IGNORE keep a reset user_version (outcome migration
        // test) from failing or overwriting newer rows on reopen.
        if version < 8 {
            let tx = db.unchecked_transaction()?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS agent_ownership (
                     agent TEXT PRIMARY KEY,
                     generation INTEGER NOT NULL,
                     placement TEXT NOT NULL,
                     launch TEXT NOT NULL,
                     leg TEXT NOT NULL,
                     owner_nonce TEXT,
                     boot_id TEXT,
                     cgroup_inode INTEGER,
                     host_cgroup TEXT,
                     root_pid INTEGER,
                     root_start_ticks INTEGER,
                     cgroup TEXT
                 );",
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO agent_ownership
                     (agent, generation, placement, launch, leg, owner_nonce,
                      boot_id, cgroup_inode, host_cgroup, root_pid,
                      root_start_ticks, cgroup)
                 SELECT id,
                        COALESCE(json_extract(record, '$.launch.seq'), 0),
                        'standalone', 'terminal', 'terminal',
                        NULL, NULL, NULL, NULL,
                        json_extract(record, '$.ownership.root_pid'),
                        json_extract(record, '$.ownership.root_start_ticks'),
                        json_extract(record, '$.ownership.cgroup')
                 FROM agents
                 WHERE json_extract(record, '$.ownership') IS NOT NULL",
                [],
            )?;
            tx.pragma_update(None, "user_version", 8)?;
            tx.commit()?;
        }
        // v0.2 W-4 (migration 10; 9 is reserved for the paused A-6 work):
        // per-launch provider session ids and restart decisions. Applies
        // cleanly on a migration-8 database; IF NOT EXISTS keeps a reset
        // user_version with the tables already present reopening fine.
        if version < 10 {
            let tx = db.unchecked_transaction()?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS provider_session_ids (
                     seq INTEGER PRIMARY KEY,
                     agent TEXT NOT NULL,
                     session_id TEXT NOT NULL
                 );
                 CREATE INDEX IF NOT EXISTS provider_session_ids_agent
                     ON provider_session_ids (agent, seq);
                 CREATE TABLE IF NOT EXISTS agent_restarts (
                     seq INTEGER PRIMARY KEY,
                     agent TEXT NOT NULL,
                     kind TEXT NOT NULL,
                     diagnostic_json TEXT,
                     work_file_status TEXT NOT NULL,
                     resumed_session_id TEXT
                 );
                 CREATE INDEX IF NOT EXISTS agent_restarts_agent
                     ON agent_restarts (agent, seq);",
            )?;
            tx.pragma_update(None, "user_version", 10)?;
            tx.commit()?;
        }
        // v0.2 exec2 (migration 11): DaemonSpawn exit delivery. The
        // supervisor's status file is consumed once by daemon tick
        // reconciliation into this table so `worker.status` keeps
        // answering after a daemon restart (R-6). Additive only.
        if version < 11 {
            let tx = db.unchecked_transaction()?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS spawn_exits (
                     worker_id TEXT PRIMARY KEY,
                     exit_code INTEGER,
                     signal INTEGER,
                     raw_status INTEGER NOT NULL
                 );",
            )?;
            tx.pragma_update(None, "user_version", 11)?;
            tx.commit()?;
        }
        // exec3b/D96: provider + estimator signature columns on
        // ownership rows (additive; no user_version bump — the v11
        // pin in the compat suite stays exact). Existence-guarded
        // so every open is idempotent, including v8-shaped DBs
        // whose agent_ownership table predates the columns.
        {
            let has_table: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'agent_ownership')",
                [],
                |row| row.get(0),
            )?;
            if has_table {
                for column in ["provider", "signature"] {
                    let exists: bool = db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('agent_ownership') WHERE name = ?1)",
                        [column],
                        |row| row.get(0),
                    )?;
                    if !exists {
                        db.execute(
                            &format!("ALTER TABLE agent_ownership ADD COLUMN {column} TEXT"),
                            [],
                        )?;
                    }
                }
            }
        }
        // M-9 legacy upgrade: rehash any plaintext lease tokens
        // stored by older builds (our tokens are 32 hex chars;
        // digests are 64). Idempotent: hashed rows are skipped.
        let has_reservations: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'reservations')",
            [],
            |row| row.get(0),
        )?;
        if has_reservations {
            let mut stmt = db.prepare(
                "SELECT id, lease_token_hash FROM reservations
                 WHERE lease_token_hash IS NOT NULL AND length(lease_token_hash) != 64",
            )?;
            let legacy: Vec<(String, String)> = stmt
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            drop(stmt);
            for (id, token) in legacy {
                db.execute(
                    "UPDATE reservations SET lease_token_hash = ?1 WHERE id = ?2",
                    params![hash_lease_token(&token), id],
                )?;
            }
        }
        Ok(Self(db))
    }
    pub fn connect(path: &Path) -> Result<Self> {
        let db = Connection::open(path)?;
        db.pragma_update(None, "synchronous", "FULL")?;
        Ok(Self(db))
    }
}
