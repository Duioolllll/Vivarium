use std::path::{Path, PathBuf};

use anyhow::Result;
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use vivarium_core::{AgentId, AgentState, Event, OwnershipRecord, Priority};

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
                 cpu_usec INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS history_signature ON history (signature, seq);
             CREATE TABLE IF NOT EXISTS snapshots (
                 agent TEXT NOT NULL,
                 number INTEGER NOT NULL,
                 ts TEXT NOT NULL,
                 PRIMARY KEY (agent, number)
             );",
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
        self.0.execute(
            "INSERT INTO history (signature, peak_bytes, cpu_usec) VALUES (?1, ?2, ?3)",
            params![signature, sample.peak_bytes, sample.cpu_usec],
        )?;
        Ok(())
    }

    pub fn samples(&self, signature: &str) -> Result<Vec<Sample>> {
        let mut statement = self.0.prepare(
            "SELECT peak_bytes, cpu_usec FROM history WHERE signature = ?1 ORDER BY seq DESC LIMIT 100"
        )?;
        let rows = statement.query_map([signature], |row| {
            Ok(Sample {
                peak_bytes: row.get(0)?,
                cpu_usec: row.get(1)?,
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
