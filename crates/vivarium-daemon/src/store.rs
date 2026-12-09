use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use vivarium_core::config::{AgentConfig, ResourceSources};
use vivarium_core::gate::{BuildCgroup, GateKey};
use vivarium_core::history::{BinaryIdentity, BoundSample, SampleOutcome};
use vivarium_core::{
    AgentId, AgentState, Event, MemoryEvents, OwnershipRecord, PlatformError, Priority,
};
use vivarium_sys::worktree::{CheckpointRegistration, RestoreOutcome, RestorePlan, RestoreUpdate};

use crate::docker::Reservation;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Agent {
    pub id: AgentId,
    pub provider: String,
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub resume_requests: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub restore_requests: BTreeMap<String, (u64, u64)>,
    pub repo: PathBuf,
    pub worktree: Option<PathBuf>,
    #[serde(default)]
    pub worktree_setup_required: bool,
    pub ownership: Option<OwnershipRecord>,
    pub state: AgentState,
    pub priority: Priority,
    pub estimate: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncapped_estimate: Option<u64>,
    pub memory_max: u64,
    #[serde(default)]
    pub cpu_weight: Option<u32>,
    #[serde(default)]
    pub cpu_max: Option<(u64, u64)>,
    #[serde(default)]
    pub resource_sources: ResourceSources,
    #[serde(default)]
    pub command: Option<AgentConfig>,
    #[serde(default)]
    pub launch: Option<AgentLaunch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<SampleOutcome>,
    pub reason: Option<String>,
    #[serde(default)]
    pub throttle: Throttle,
    // Set before stopping the workload so recovery can resume an interrupted stop.
    #[serde(default)]
    pub stop_intent: Option<StopIntent>,
}

impl Agent {
    pub fn cpu_weight_under(&self, pressure: Option<u32>) -> Option<u32> {
        match (self.cpu_weight, pressure) {
            (Some(manual), Some(pressure)) => Some(manual.min(pressure)),
            (manual, pressure) => manual.or(pressure),
        }
    }

    pub fn cpu_max_under(&self, pressure: Option<(u64, u64)>) -> Option<(u64, u64)> {
        match (self.cpu_max, pressure) {
            (Some(manual), Some(pressure)) => {
                let manual_rate = u128::from(manual.0) * u128::from(pressure.1);
                let pressure_rate = u128::from(pressure.0) * u128::from(manual.1);
                Some(if manual_rate <= pressure_rate {
                    manual
                } else {
                    pressure
                })
            }
            (manual, pressure) => manual.or(pressure),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AgentLaunch {
    pub seq: i64,
    pub scoped: bool,
    pub start_events: Option<MemoryEvents>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) struct FinishedSample {
    pub outcome: SampleOutcome,
    pub peak: Option<u64>,
    pub cpu: Option<u64>,
    pub limit: Option<u64>,
    pub finished_at: i64,
}

impl FinishedSample {
    pub fn sample_id(launch: i64) -> String {
        format!("launch:{launch}")
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Throttle {
    pub memory_high: bool,
    pub cpu_freeze: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StopIntent {
    pub state: AgentState,
    pub reason: String,
    pub checkpoint: Option<u64>,
    #[serde(default)]
    pub started: bool,
}

impl StopIntent {
    pub fn uncheckpointed_eviction(&self) -> bool {
        self.state == AgentState::Evicted && self.checkpoint.is_none()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Sample {
    pub peak_bytes: u64,
    pub cpu_usec: u64,
    #[serde(default)]
    pub memory_source: UsageSource,
    #[serde(default)]
    pub cpu_source: UsageSource,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UsageSource {
    #[default]
    Unknown,
    Cgroup,
    Wait4,
}

impl UsageSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Cgroup => "cgroup",
            Self::Wait4 => "wait4",
        }
    }
}

impl From<String> for UsageSource {
    fn from(value: String) -> Self {
        match value.as_str() {
            "cgroup" => Self::Cgroup,
            "wait4" => Self::Wait4,
            _ => Self::Unknown,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Build {
    pub cgroup: BuildCgroup,
    pub agent: AgentId,
    pub key: GateKey,
    pub signature: String,
    pub estimate: u64,
    pub command: Option<crate::docker::ProcessIdentity>,
    pub lingering: bool,
    pub fallback_sample: Option<Sample>,
    pub peak: Option<u64>,
    pub cpu: Option<u64>,
    #[serde(skip)]
    pub current: Option<u64>,
}

impl Build {
    pub fn id(&self) -> String {
        self.cgroup.path.to_string_lossy().into_owned()
    }

    pub fn observe(&mut self, usage: &vivarium_core::gate::BuildUsage) {
        self.current = usage.memory_current;
        self.peak = self.peak.max(usage.memory_peak);
        self.cpu = self.cpu.max(usage.cpu_usage_usec);
    }
}

const RESTORE_RECEIPTS: usize = 1024;

pub(crate) struct Store(Connection);

pub(crate) struct PendingRestore {
    pub request_id: Option<String>,
    pub target: u64,
    pub plan: RestorePlan,
}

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
    pub fn open(path: &Path) -> Result<Self> {
        let db = Connection::open(path)?;
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;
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
        Ok(Self(db))
    }

    pub fn connect(path: &Path) -> Result<Self> {
        let db = Connection::open(path)?;
        db.pragma_update(None, "synchronous", "FULL")?;
        Ok(Self(db))
    }

    pub fn agent(&self, id: &AgentId) -> Result<Agent> {
        let record: String =
            self.0
                .query_row("SELECT record FROM agents WHERE id = ?1", [&id.0], |row| {
                    row.get(0)
                })?;
        Ok(serde_json::from_str(&record)?)
    }

    // State and stop intent belong to the scheduler. Publish only launch
    // evidence, so a concurrent stop intent survives either write order.
    pub fn prepare_launch(&self, id: &AgentId, worktree: &Path) -> Result<()> {
        Self::write_launch(&self.0, id, worktree, None, None)
    }

    pub fn register_launch(
        &mut self,
        record: &OwnershipRecord,
        signature: &str,
        binary: Option<&BinaryIdentity>,
        manual_max: Option<u64>,
        scoped: bool,
        start_events: Option<MemoryEvents>,
    ) -> Result<()> {
        let tx = self.0.transaction()?;
        tx.execute(
            "INSERT INTO agent_launches (signature, binary, manual_max) VALUES (?1, ?2, ?3)",
            params![
                signature,
                binary.map(serde_json::to_string).transpose()?,
                manual_max.map(|n| n.to_string())
            ],
        )?;
        let launch = AgentLaunch {
            seq: tx.last_insert_rowid(),
            scoped,
            start_events,
        };
        Self::write_launch(
            &tx,
            &record.agent,
            &record.worktree,
            Some(record),
            Some(launch),
        )?;
        tx.commit()?;
        Ok(())
    }

    fn write_launch(
        db: &Connection,
        id: &AgentId,
        worktree: &Path,
        record: Option<&OwnershipRecord>,
        launch: Option<AgentLaunch>,
    ) -> Result<()> {
        let count = db.execute(
            "UPDATE agents SET record = json_set(record, '$.worktree', json(?2),
                 '$.ownership', json(?3), '$.reason', ?4, '$.launch', json(?5),
                 '$.worktree_setup_required', json('true'))
             WHERE id = ?1 AND json_extract(record, '$.state') = 'Starting'",
            params![
                id.0,
                serde_json::to_string(worktree)?,
                serde_json::to_string(&record)?,
                if record.is_some() {
                    "launch_prepared"
                } else {
                    "launching"
                },
                serde_json::to_string(&launch)?,
            ],
        )?;
        anyhow::ensure!(count == 1, "agent is no longer starting");
        Ok(())
    }

    pub fn cancel_launch(&self, id: &AgentId, intent: &StopIntent) -> Result<()> {
        let count = self.0.execute(
            "UPDATE agents SET record = json_set(record, '$.stop_intent', json(?2))
             WHERE id = ?1 AND json_extract(record, '$.state') = 'Starting'",
            params![id.0, serde_json::to_string(intent)?],
        )?;
        anyhow::ensure!(count == 1, "agent is no longer starting");
        Ok(())
    }

    pub fn record_starting_resume(&self, id: &AgentId, request_id: &str) -> Result<()> {
        let count = self.0.execute(
            "UPDATE agents SET record = json_set(record, '$.resume_requests',
                 json_insert(COALESCE(json_extract(record, '$.resume_requests'), '[]'), '$[#]', ?2))
             WHERE id = ?1 AND json_extract(record, '$.state') = 'Starting'",
            params![id.0, request_id],
        )?;
        anyhow::ensure!(count == 1, "agent is no longer starting");
        Ok(())
    }

    // Only the worker about to terminate may cross this boundary. A concurrent
    // user stop can replace the intent, in which case it needs no emergency marker.
    pub fn begin_emergency_stop(&self, record: &OwnershipRecord) -> Result<()> {
        self.0.execute(
            "UPDATE agents SET record = json_set(record, '$.stop_intent.started', json('true'))
             WHERE id = ?1 AND json_extract(record, '$.ownership') = json(?2)
               AND json_extract(record, '$.stop_intent.state') = 'Evicted'
               AND json_extract(record, '$.stop_intent.checkpoint') IS NULL",
            params![record.agent.0, serde_json::to_string(record)?],
        )?;
        Ok(())
    }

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

    pub fn agents(&self) -> Result<Vec<Agent>> {
        let mut statement = self.0.prepare("SELECT record FROM agents ORDER BY rowid")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    pub fn docker_reservations(&self) -> Result<BTreeMap<String, Reservation>> {
        let mut statement = self
            .0
            .prepare("SELECT id, record FROM docker_reservations")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.map(|row| {
            let (id, record) = row?;
            Ok((id, serde_json::from_str(&record)?))
        })
        .collect()
    }

    pub fn builds(&self) -> Result<BTreeMap<PathBuf, Build>> {
        let mut statement = self.0.prepare("SELECT record FROM builds")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.map(|row| {
            let build: Build = serde_json::from_str(&row?)?;
            Ok((build.cgroup.path.clone(), build))
        })
        .collect()
    }

    pub fn save_build(&mut self, build: &Build, event: Option<&Event>) -> Result<()> {
        let tx = self.0.transaction()?;
        tx.execute(
            "INSERT INTO builds (id, record) VALUES (?1, ?2)
             ON CONFLICT (id) DO UPDATE SET record = excluded.record",
            params![build.id(), serde_json::to_string(build)?],
        )?;
        if let Some(event) = event {
            Self::insert_event(&tx, event)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn finish_build(&mut self, build: &Build, sample: Option<&Sample>) -> Result<()> {
        let tx = self.0.transaction()?;
        tx.execute("DELETE FROM builds WHERE id = ?1", [build.id()])?;
        if let Some(sample) = sample {
            Self::insert_sample(&tx, &build.signature, sample)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn update_docker(
        &mut self,
        remove: &[String],
        upsert: &BTreeMap<String, Reservation>,
    ) -> Result<()> {
        if remove.is_empty() && upsert.is_empty() {
            return Ok(());
        }
        let tx = self.0.transaction()?;
        for id in remove {
            tx.execute("DELETE FROM docker_reservations WHERE id = ?1", [id])?;
        }
        for (id, record) in upsert {
            tx.execute(
                "INSERT INTO docker_reservations (id, record) VALUES (?1, ?2)
                 ON CONFLICT (id) DO UPDATE SET record = excluded.record",
                params![id, serde_json::to_string(record)?],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn save(&mut self, agent: &Agent, event: Option<&Event>) -> Result<()> {
        self.save_with_history(agent, event, None).map(|_| ())
    }

    pub fn save_with_history(
        &mut self,
        agent: &Agent,
        event: Option<&Event>,
        history: Option<(i64, FinishedSample)>,
    ) -> Result<Option<anyhow::Error>> {
        self.save_agent(agent, event, history, None)
    }

    pub fn save_agent(
        &mut self,
        agent: &Agent,
        event: Option<&Event>,
        history: Option<(i64, FinishedSample)>,
        restored: Option<u64>,
    ) -> Result<Option<anyhow::Error>> {
        let mut tx = self.0.transaction()?;
        tx.execute(
            "INSERT INTO agents (id, record) VALUES (?1, ?2)
             ON CONFLICT (id) DO UPDATE SET record = excluded.record",
            params![agent.id.0, serde_json::to_string(agent)?],
        )?;
        if let Some(event) = event {
            Self::insert_event(&tx, event)?;
        }
        let mut history_error = None;
        if let Some((launch, sample)) = history {
            // Commit the sample with the terminal state if moving it to history fails.
            tx.execute(
                "INSERT INTO pending_history (launch_seq, sample) VALUES (?1, ?2)
                 ON CONFLICT (launch_seq) DO NOTHING",
                params![launch, serde_json::to_string(&sample)?],
            )?;
            let savepoint = tx.savepoint()?;
            match Self::drain_finished_sample(&savepoint, launch) {
                Ok(()) => savepoint.commit()?,
                Err(err) => {
                    savepoint.finish()?;
                    history_error = Some(err);
                }
            }
        }
        if let Some(saved) = restored {
            let changed = tx.execute(
                "UPDATE restore_operations SET complete = 1,
                     completion_seq = (SELECT COALESCE(MAX(completion_seq), 0) + 1 FROM restore_operations)
                 WHERE agent = ?1 AND saved = ?2 AND NOT complete
                   AND (after_index IS NULL OR preserved IS NOT NULL)",
                params![agent.id.0, saved],
            )?;
            anyhow::ensure!(changed == 1, "restore journal entry is missing");
            tx.execute(
                "DELETE FROM restore_operations WHERE complete AND request_id IS NULL",
                [],
            )?;
            tx.execute(
                "DELETE FROM restore_operations WHERE seq IN (
                    SELECT seq FROM restore_operations WHERE complete
                    ORDER BY completion_seq DESC LIMIT -1 OFFSET ?1
                 )",
                [RESTORE_RECEIPTS],
            )?;
        }
        tx.commit()?;
        Ok(history_error)
    }

    pub fn pending_history(&self, limit: usize) -> Result<Vec<i64>> {
        let mut statement = self
            .0
            .prepare("SELECT launch_seq FROM pending_history ORDER BY launch_seq LIMIT ?1")?;
        let launches = statement.query_map([limit], |row| row.get(0))?;
        Ok(launches.collect::<rusqlite::Result<_>>()?)
    }

    pub fn retry_finished_sample(&mut self, launch: i64) -> Result<()> {
        // Take the write lock before reading so a concurrent replay can finish
        // first without leaving this transaction with a stale read snapshot.
        let tx = self
            .0
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        Self::drain_finished_sample(&tx, launch)?;
        tx.commit()?;
        Ok(())
    }

    fn drain_finished_sample(db: &Connection, launch: i64) -> Result<()> {
        let pending: Option<String> = db
            .query_row(
                "SELECT sample FROM pending_history WHERE launch_seq = ?1",
                [launch],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(pending) = pending {
            Self::insert_finished_sample(db, launch, &serde_json::from_str(&pending)?)?;
            db.execute(
                "DELETE FROM pending_history WHERE launch_seq = ?1",
                [launch],
            )?;
        }
        Ok(())
    }

    fn insert_finished_sample(
        db: &Connection,
        launch: i64,
        sample: &FinishedSample,
    ) -> rusqlite::Result<()> {
        db.execute(
            "INSERT INTO history (signature, peak_bytes, cpu_usec, memory_source, cpu_source,
                outcome, launch_seq, memory_limit, finished_at, sample_id)
             SELECT signature, ?2, ?3, ?4, ?5, ?6, seq, ?7, ?8, ?9 FROM agent_launches WHERE seq = ?1
             ON CONFLICT (sample_id) WHERE sample_id IS NOT NULL DO NOTHING",
            params![
                launch,
                sample.peak.unwrap_or(0),
                sample.cpu.unwrap_or(0),
                if sample.peak.is_some() { "cgroup" } else { "unknown" },
                if sample.cpu.is_some() { "cgroup" } else { "unknown" },
                sample.outcome.as_str(),
                sample.limit.map(|n| n.to_string()),
                sample.finished_at,
                FinishedSample::sample_id(launch),
            ],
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

    pub fn sample(&self, signature: &str, sample: &Sample) -> Result<()> {
        Self::insert_sample(&self.0, signature, sample)
    }

    pub fn sample_once(&self, signature: &str, sample: &Sample, sample_id: &str) -> Result<()> {
        self.0.execute(
            "INSERT OR IGNORE INTO history
             (signature, peak_bytes, cpu_usec, memory_source, cpu_source, sample_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                signature,
                sample.peak_bytes,
                sample.cpu_usec,
                sample.memory_source.as_str(),
                sample.cpu_source.as_str(),
                sample_id,
            ],
        )?;
        Ok(())
    }

    fn insert_sample(db: &Connection, signature: &str, sample: &Sample) -> Result<()> {
        db.execute(
            "INSERT INTO history (signature, peak_bytes, cpu_usec, memory_source, cpu_source)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                signature,
                sample.peak_bytes,
                sample.cpu_usec,
                sample.memory_source.as_str(),
                sample.cpu_source.as_str()
            ],
        )?;
        Ok(())
    }

    pub fn samples(&self, signature: &str) -> Result<Vec<Sample>> {
        let mut statement = self.0.prepare(
            "SELECT peak_bytes, cpu_usec, memory_source, cpu_source FROM history
             WHERE signature = ?1 ORDER BY seq DESC LIMIT 100",
        )?;
        let rows = statement.query_map([signature], |row| {
            Ok(Sample {
                peak_bytes: row.get(0)?,
                cpu_usec: row.get(1)?,
                memory_source: row.get::<_, String>(2)?.into(),
                cpu_source: row.get::<_, String>(3)?.into(),
            })
        })?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    pub fn agent_peaks(&self, signature: &str, legacy: &str) -> Result<Vec<u64>> {
        let mut statement = self.0.prepare(
            "SELECT peak_bytes FROM history
             WHERE signature IN (?1, ?2) AND outcome IN ('clean', 'unknown')
               AND (launch_seq IS NULL OR memory_source != 'unknown')
             ORDER BY seq DESC LIMIT 100",
        )?;
        let rows = statement.query_map([signature, legacy], |row| row.get(0))?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    pub fn bound_samples(
        &self,
        signature: &str,
        binary: &BinaryIdentity,
        ttl_runs: u64,
    ) -> Result<Vec<BoundSample>> {
        let mut statement = self.0.prepare(
            "WITH recent AS (
                 SELECT seq, manual_max, row_number() OVER (ORDER BY seq DESC) - 1 AS later
                 FROM agent_launches WHERE signature = ?1 AND binary = ?2
                 ORDER BY seq DESC LIMIT ?3
             )
             SELECT h.outcome, h.peak_bytes, h.memory_source, h.memory_limit,
                    recent.manual_max, h.finished_at, recent.later
             FROM history h JOIN recent ON h.launch_seq = recent.seq
             WHERE h.signature = ?1 ORDER BY recent.seq",
        )?;
        let field = |row: &rusqlite::Row<'_>, index| -> rusqlite::Result<Option<u64>> {
            Ok(row
                .get::<_, Option<String>>(index)?
                .and_then(|s| s.parse().ok()))
        };
        let rows = statement.query_map(
            params![
                signature,
                serde_json::to_string(binary)?,
                i64::try_from(ttl_runs).unwrap_or(i64::MAX)
            ],
            |row| {
                Ok(BoundSample {
                    outcome: SampleOutcome::from_str_or_unknown(&row.get::<_, String>(0)?),
                    peak: if row.get::<_, String>(2)? == "unknown" {
                        None
                    } else {
                        Some(row.get(1)?)
                    },
                    memory_limit: field(row, 3)?,
                    manual_max: field(row, 4)?,
                    finished_at: row.get(5)?,
                    later_launches: row.get(6)?,
                })
            },
        )?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }

    pub fn journal_restore(
        &self,
        agent: &AgentId,
        request_id: Option<&str>,
        target: u64,
        update: RestoreUpdate<'_>,
    ) -> Result<()> {
        match update {
            RestoreUpdate::Prepared(plan) => self.prepare_restore(agent, request_id, target, plan),
            RestoreUpdate::CheckoutReady(result) => self.record_restore_checkout(agent, result),
        }
    }

    pub fn record_restore_checkout(&self, agent: &AgentId, result: &RestoreOutcome) -> Result<()> {
        // Git paths can contain arbitrary non-NUL bytes. Preserve them across a restart.
        // Recovery can add staged paths to a previously recorded checkout.
        let paths: Vec<_> = result
            .preserved
            .iter()
            .map(|path| path.as_os_str().as_bytes())
            .collect();
        let changed = self.0.execute(
            "UPDATE restore_operations SET preserved = ?3
             WHERE agent = ?1 AND saved = ?2 AND NOT complete",
            params![agent.0, result.saved, serde_json::to_string(&paths)?],
        )?;
        anyhow::ensure!(changed == 1, "restore checkout journal entry is missing");
        Ok(())
    }

    pub fn prepare_restore(
        &self,
        agent: &AgentId,
        request_id: Option<&str>,
        target: u64,
        plan: &RestorePlan,
    ) -> Result<()> {
        let tx = self.0.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO restore_operations
                (agent, request_id, target, saved, before_tree, after_tree, after_index)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                agent.0,
                request_id,
                target,
                plan.saved,
                plan.before,
                plan.after,
                plan.after_index
            ],
        )?;
        tx.execute(
            "DELETE FROM restore_snapshots WHERE agent = ?1 AND request_id = ?2 AND saved = ?3",
            params![agent.0, request_id, plan.saved],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn pending_restore(&self, agent: &AgentId) -> Result<Option<PendingRestore>> {
        let row = self
            .0
            .query_row(
                "SELECT request_id, target, saved, before_tree, after_tree, after_index, preserved
                 FROM restore_operations WHERE agent = ?1 AND NOT complete",
                [&agent.0],
                |row| {
                    Ok((
                        PendingRestore {
                            request_id: row.get(0)?,
                            target: row.get(1)?,
                            plan: RestorePlan {
                                saved: row.get(2)?,
                                before: row.get(3)?,
                                after: row.get(4)?,
                                after_index: row.get(5)?,
                                checkout_ready: None,
                            },
                        },
                        row.get::<_, Option<String>>(6)?,
                    ))
                },
            )
            .optional()?;
        row.map(|(mut pending, paths)| {
            pending.plan.checkout_ready =
                paths.as_deref().map(Self::preserved_paths).transpose()?;
            Ok(pending)
        })
        .transpose()
    }

    fn preserved_paths(paths: &str) -> Result<Vec<PathBuf>> {
        let paths: Vec<Vec<u8>> = serde_json::from_str(paths)?;
        Ok(paths
            .into_iter()
            .map(|path| OsString::from_vec(path).into())
            .collect())
    }

    pub fn restore_result(
        &self,
        agent: &AgentId,
        request_id: &str,
    ) -> Result<Option<(u64, RestoreOutcome)>> {
        let row = self
            .0
            .query_row(
                "SELECT target, saved, preserved FROM restore_operations
                 WHERE agent = ?1 AND request_id = ?2 AND complete",
                params![agent.0, request_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get::<_, Option<String>>(2)?)),
            )
            .optional()?;
        row.map(|(target, saved, paths)| {
            let preserved = paths
                .as_deref()
                .map(Self::preserved_paths)
                .transpose()?
                .unwrap_or_default();
            Ok((target, RestoreOutcome { saved, preserved }))
        })
        .transpose()
    }

    pub fn checkpoint_registration<'a>(&'a self, agent: &'a AgentId) -> CheckpointRow<'a> {
        CheckpointRow {
            store: self,
            agent,
            restore: None,
        }
    }

    pub fn restore_registration<'a>(
        &'a self,
        agent: &'a AgentId,
        request_id: Option<&'a str>,
        target: u64,
    ) -> CheckpointRow<'a> {
        CheckpointRow {
            store: self,
            agent,
            restore: request_id.map(|id| (id, target)),
        }
    }

    pub fn reconcile_checkpoints(
        &self,
        agent: &AgentId,
        refs: &BTreeMap<u64, String>,
    ) -> Result<()> {
        let tx = self.0.unchecked_transaction()?;
        let mut orphans: BTreeSet<_> = refs.keys().copied().collect();
        let rows = {
            let mut stmt =
                tx.prepare("SELECT number, oid, status FROM snapshots WHERE agent = ?1")?;
            let rows = stmt.query_map([&agent.0], |row| {
                Ok((
                    row.get::<_, u64>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (number, oid, status) in rows {
            orphans.remove(&number);
            let matching_ref = refs
                .get(&number)
                .filter(|commit| oid.as_ref().map_or(true, |oid| oid == *commit));
            let next = if matching_ref.is_some() {
                "complete"
            } else {
                "failed"
            };
            if status != next || oid.is_none() && matching_ref.is_some() {
                tx.execute(
                    "UPDATE snapshots SET status = ?3, oid = COALESCE(oid, ?4)
                     WHERE agent = ?1 AND number = ?2",
                    params![agent.0, number, next, matching_ref],
                )?;
            }
        }
        tx.commit()?;
        for number in orphans {
            eprintln!(
                "vivarium: leaving unregistered checkpoint ref refs/vivarium/{agent}/cp-{number}"
            );
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn snapshot(&self, agent: &AgentId, number: u64, ts: &str) -> Result<()> {
        self.0.execute(
            "INSERT OR IGNORE INTO snapshots (agent, number, ts) VALUES (?1, ?2, ?3)",
            params![agent.0, number, ts],
        )?;
        Ok(())
    }

    pub fn has_snapshot(&self, agent: &AgentId, number: u64) -> Result<bool> {
        Ok(self
            .0
            .query_row(
                "SELECT 1 FROM snapshots WHERE agent = ?1 AND number = ?2 AND status = 'complete'",
                params![agent.0, number],
                |row| row.get::<_, u8>(0),
            )
            .optional()?
            .is_some())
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
                assert_eq!(version_after, 6);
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
            6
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
}
