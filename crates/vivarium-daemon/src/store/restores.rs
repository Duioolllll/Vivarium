//! Checkpoint/restore journal persistence.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;

use anyhow::Result;
use rusqlite::{params, OptionalExtension};
use vivarium_core::AgentId;
use vivarium_sys::worktree::{RestoreOutcome, RestorePlan, RestoreUpdate};

use super::{CheckpointRow, Store};

pub(crate) struct PendingRestore {
    pub request_id: Option<String>,
    pub target: u64,
    pub plan: RestorePlan,
}

impl Store {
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
