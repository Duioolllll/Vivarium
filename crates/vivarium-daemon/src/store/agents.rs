//! Agent records and launch registration persistence.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use vivarium_core::admission::Reason;
use vivarium_core::config::{AgentConfig, ResourceSources};
use vivarium_core::history::{BinaryIdentity, SampleOutcome};
use vivarium_core::{
    AgentId, AgentState, Event, MemoryEvents, OwnershipRecord, Priority,
};

use crate::providers::PendingRestart;

use super::{FinishedSample, RESTORE_RECEIPTS, Store, Throttle};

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
    /// Typed mirror of a capacity-exceeded queue reason (F-18):
    /// derived from `reason` at write/load time and never
    /// re-parsed at read sites.
    #[serde(default)]
    pub capacity_reason: bool,
    #[serde(default)]
    pub throttle: Throttle,
    // Set before stopping the workload so recovery can resume an interrupted stop.
    #[serde(default)]
    pub stop_intent: Option<StopIntent>,
    // W-4 restart context for the next launch (set at eviction requeue
    // and at user resume; consumed and cleared by the launch worker).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_restart: Option<PendingRestart>,
}

fn reason_is_capacity(reason: Option<&str>) -> bool {
    reason.is_some_and(|reason| reason.starts_with(Reason::ReservationExceedsCapacity.as_str()))
}

impl Agent {
    pub fn set_reason(&mut self, reason: Option<String>) {
        self.capacity_reason = reason_is_capacity(reason.as_deref());
        self.reason = reason;
    }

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

impl Store {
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
        let generation = launch.seq;
        Self::write_launch(
            &tx,
            &record.agent,
            &record.worktree,
            Some(record),
            Some(launch),
        )?;
        Self::upsert_terminal_ownership(&tx, record, generation)?;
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

    pub fn agents(&self) -> Result<Vec<Agent>> {
        let mut statement = self.0.prepare("SELECT record FROM agents ORDER BY rowid")?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.map(|row| {
            let mut agent: Agent = serde_json::from_str(&row?)?;
            // Legacy rows predate the typed flag: derive it once at
            // the persistence boundary (F-18), never re-parse later.
            agent.capacity_reason = reason_is_capacity(agent.reason.as_deref());
            Ok(agent)
        })
        .collect()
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
}
