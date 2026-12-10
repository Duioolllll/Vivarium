//! Provider session ids + restart decisions (W-4).

use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use vivarium_core::AgentId;
use vivarium_providers::{RestartKind, ResumeUnsupported};

use crate::providers::{WorkFileStatus, restart_kind_from_name, restart_kind_name};

use super::Store;

/// One persisted W-4 restart decision (migration 10), keyed by the
/// launch sequence it started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RestartRecord {
    pub agent: AgentId,
    pub kind: RestartKind,
    pub diagnostic: Option<ResumeUnsupported>,
    pub work_file_status: WorkFileStatus,
    pub resumed_session_id: Option<String>,
}


impl Store {
    /// Record the provider session id for one launch (`seq` is the
    /// `agent_launches` sequence of that run). Re-recording the same
    /// launch replaces the id.
    pub fn record_session_id(&self, seq: i64, agent: &AgentId, session_id: &str) -> Result<()> {
        self.0.execute(
            "INSERT OR REPLACE INTO provider_session_ids (seq, agent, session_id)
             VALUES (?1, ?2, ?3)",
            params![seq, agent.0, session_id],
        )?;
        Ok(())
    }

    /// The most recently recorded provider session id for an agent.
    pub fn latest_session_id(&self, agent: &AgentId) -> Result<Option<String>> {
        let id = self
            .0
            .query_row(
                "SELECT session_id FROM provider_session_ids
                 WHERE agent = ?1 ORDER BY seq DESC LIMIT 1",
                [&agent.0],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(id)
    }

    /// The provider session id recorded for one launch, if any.
    #[allow(dead_code)] // read by tests; written by the launch worker
    pub fn session_id_for_launch(&self, seq: i64) -> Result<Option<String>> {
        let id = self
            .0
            .query_row(
                "SELECT session_id FROM provider_session_ids WHERE seq = ?1",
                [seq],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(id)
    }

    /// Persist the restart decision that started launch `seq`.
    pub fn record_restart(
        &self,
        seq: i64,
        agent: &AgentId,
        kind: RestartKind,
        diagnostic: Option<&ResumeUnsupported>,
        work_files: WorkFileStatus,
        resumed_session_id: Option<&str>,
    ) -> Result<()> {
        self.0.execute(
            "INSERT OR REPLACE INTO agent_restarts
                 (seq, agent, kind, diagnostic_json, work_file_status, resumed_session_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                seq,
                agent.0,
                restart_kind_name(kind),
                diagnostic.map(serde_json::to_string).transpose()?,
                work_files.as_str(),
                resumed_session_id,
            ],
        )?;
        Ok(())
    }

    /// The restart decision that started launch `seq`, if recorded.
    #[allow(dead_code)] // read by tests; written by the launch worker
    pub fn restart_for_launch(&self, seq: i64) -> Result<Option<RestartRecord>> {
        let row = self
            .0
            .query_row(
                "SELECT agent, kind, diagnostic_json, work_file_status, resumed_session_id
                 FROM agent_restarts WHERE seq = ?1",
                [seq],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                },
            )
            .optional()?;
        row.map(|(agent, kind, diagnostic, work_files, resumed)| {
            let kind = restart_kind_from_name(&kind)
                .ok_or_else(|| anyhow::anyhow!("unknown restart kind in store: {kind}"))?;
            let work_file_status = WorkFileStatus::from_name(&work_files).ok_or_else(|| {
                anyhow::anyhow!("unknown work-file status in store: {work_files}")
            })?;
            let diagnostic = diagnostic
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?;
            Ok(RestartRecord {
                agent: AgentId(agent),
                kind,
                diagnostic,
                work_file_status,
                resumed_session_id: resumed,
            })
        })
        .transpose()
    }

    /// Clear the pending-restart context once the launch worker has
    /// consumed it. Guarded on `Starting`, like the other launch
    /// receipt updates: anything else means the context was already
    /// handled or superseded.
    pub fn clear_pending_restart(&self, id: &AgentId) -> Result<()> {
        let count = self.0.execute(
            "UPDATE agents SET record = json_set(record, '$.pending_restart', json('null'))
             WHERE id = ?1 AND json_extract(record, '$.state') = 'Starting'",
            [&id.0],
        )?;
        anyhow::ensure!(count == 1, "agent is no longer starting");
        Ok(())
    }
}
