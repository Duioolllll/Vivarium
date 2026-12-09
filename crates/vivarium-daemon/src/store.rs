use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use vivarium_core::gate::{BuildCgroup, GateKey};
use vivarium_core::{AgentId, AgentState, Event, OwnershipRecord, Priority};

use crate::docker::Reservation;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Agent {
    pub id: AgentId,
    pub provider: String,
    pub repo: PathBuf,
    pub worktree: Option<PathBuf>,
    pub ownership: Option<OwnershipRecord>,
    pub state: AgentState,
    pub priority: Priority,
    pub estimate: u64,
    pub memory_max: u64,
    pub reason: Option<String>,
    #[serde(default)]
    pub throttle: Throttle,
    // Set before stopping the workload so recovery can resume an interrupted stop.
    #[serde(default)]
    pub stop_intent: Option<StopIntent>,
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

pub(crate) struct Store(Connection);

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
                 sample_id TEXT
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
             );",
        )?;
        for column in ["memory_source", "cpu_source", "sample_id"] {
            if !db.query_row(
                "SELECT EXISTS (SELECT 1 FROM pragma_table_info('history') WHERE name = ?1)",
                [column],
                |row| row.get::<_, bool>(0),
            )? {
                let definition = if column == "sample_id" {
                    "TEXT"
                } else {
                    "TEXT NOT NULL DEFAULT 'unknown'"
                };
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
    pub fn prepare_launch(
        &self,
        id: &AgentId,
        worktree: &Path,
        record: Option<&OwnershipRecord>,
    ) -> Result<()> {
        let count = self.0.execute(
            "UPDATE agents SET record = json_set(record, '$.worktree', json(?2),
                 '$.ownership', json(?3), '$.reason', ?4)
             WHERE id = ?1 AND json_extract(record, '$.state') = 'Starting'",
            params![
                id.0,
                serde_json::to_string(worktree)?,
                serde_json::to_string(&record)?,
                if record.is_some() {
                    "launch_prepared"
                } else {
                    "launching"
                }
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
        let tx = self.0.transaction()?;
        tx.execute(
            "INSERT INTO agents (id, record) VALUES (?1, ?2)
             ON CONFLICT (id) DO UPDATE SET record = excluded.record",
            params![agent.id.0, serde_json::to_string(agent)?],
        )?;
        if let Some(event) = event {
            Self::insert_event(&tx, event)?;
        }
        tx.commit()?;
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
                "SELECT 1 FROM snapshots WHERE agent = ?1 AND number = ?2",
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
                INSERT INTO history (signature, peak_bytes, cpu_usec) VALUES ('build', 600, 95);",
            )
            .unwrap();
        drop(previous);
        for _ in 0..2 {
            let store = Store::open(&path).unwrap();
            let samples = store.samples("build").unwrap();
            assert_eq!(samples[0].peak_bytes, 600);
            assert_eq!(samples[0].cpu_usec, 95);
            assert_eq!(samples[0].memory_source, UsageSource::Unknown);
            assert_eq!(samples[0].cpu_source, UsageSource::Unknown);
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
}
