//! Ownership-proof rows (Terminal/InPlace/Supervised legs, spawn exits).

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use vivarium_core::runtime_model::{Launch, Placement};
use vivarium_core::{AgentId, OwnershipRecord};

use super::Store;

/// Delivered DaemonSpawn exit: (exit_code, signal, raw_status).
pub(crate) type SpawnExit = (Option<i32>, Option<i32>, i32);

/// Persisted v0.2 ownership fields for one agent (migration 8, ARCH §3).
/// `placement`/`launch` are the frozen core enum names
/// (`Placement::Standalone`, `Launch::Terminal`); `leg` is
/// `OwnershipLeg::Terminal`'s name. Identity fields (`owner_nonce`,
/// `boot_id`, `cgroup_inode`, `host_cgroup`) are NULL for rows migrated
/// from v0.1, which keep using the v0.1 triple-match rule exactly.
#[allow(dead_code)] // read by recovery/tests; written at register_launch
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OwnershipFields {
    pub agent: AgentId,
    pub generation: i64,
    pub placement: String,
    pub launch: String,
    pub leg: String,
    pub owner_nonce: Option<String>,
    pub boot_id: Option<String>,
    pub cgroup_inode: Option<i64>,
    pub host_cgroup: Option<String>,
    pub root_pid: Option<i64>,
    pub root_start_ticks: Option<i64>,
    pub cgroup: Option<String>,
    pub provider: Option<String>,
    pub signature: Option<String>,
}

impl Store {
    /// Persist the v0.2 Terminal ownership fields for a new launch in the
    /// same transaction as the launch. Boot id / cgroup inode are filled
    /// in separately by the caller that knows them (see
    /// `fill_ownership_identity`); they are never cleared here.
    pub(super) fn upsert_terminal_ownership(
        db: &Connection,
        record: &OwnershipRecord,
        generation: i64,
    ) -> Result<()> {
        db.execute(
            "INSERT INTO agent_ownership
                 (agent, generation, placement, launch, leg, owner_nonce,
                  boot_id, cgroup_inode, host_cgroup, root_pid,
                  root_start_ticks, cgroup)
             VALUES (?1, ?2, ?3, ?4, 'terminal', ?5, NULL, NULL, NULL, ?6, ?7, ?8)
             ON CONFLICT (agent) DO UPDATE SET
                 generation = excluded.generation,
                 placement = excluded.placement,
                 launch = excluded.launch,
                 leg = excluded.leg,
                 owner_nonce = excluded.owner_nonce,
                 root_pid = excluded.root_pid,
                 root_start_ticks = excluded.root_start_ticks,
                 cgroup = excluded.cgroup",
            params![
                record.agent.0,
                generation,
                Placement::Standalone.as_str(),
                Launch::Terminal.as_str(),
                record.owner_token,
                i64::from(record.root_pid),
                record.root_start_ticks as i64,
                record.cgroup,
            ],
        )?;
        Ok(())
    }

    /// Read the persisted v0.2 ownership fields for one agent, if any.
    #[allow(dead_code)] // recovery/tests read it; launch writes it
    pub fn ownership_fields(&self, id: &AgentId) -> Result<Option<OwnershipFields>> {
        let row = self
            .0
            .query_row(
                "SELECT generation, placement, launch, leg, owner_nonce, boot_id,
                        cgroup_inode, host_cgroup, root_pid, root_start_ticks, cgroup, provider, signature
                 FROM agent_ownership WHERE agent = ?1",
                [&id.0],
                |row| {
                    Ok(OwnershipFields {
                        agent: id.clone(),
                        generation: row.get(0)?,
                        placement: row.get(1)?,
                        launch: row.get(2)?,
                        leg: row.get(3)?,
                        owner_nonce: row.get(4)?,
                        boot_id: row.get(5)?,
                        cgroup_inode: row.get(6)?,
                        host_cgroup: row.get(7)?,
                        root_pid: row.get(8)?,
                        root_start_ticks: row.get(9)?,
                        cgroup: row.get(10)?,
                        provider: row.get(11)?,
                        signature: row.get(12)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// Persist the InPlaceExec (Standalone) ownership row before the
    /// workload execs (migration 8, `leg = in_place`). The cgroup inode
    /// is filled later by daemon tracking (`fill_in_place_cgroup`) once
    /// the scope exists.
    #[allow(clippy::too_many_arguments)]
    pub fn record_in_place_ownership(
        &self,
        agent: &AgentId,
        generation: i64,
        owner_nonce: &str,
        boot_id: &str,
        root_pid: u32,
        root_start_ticks: u64,
        cgroup: &str,
        provider: &str,
        signature: &str,
    ) -> Result<()> {
        self.0.execute(
            "INSERT INTO agent_ownership
                 (agent, generation, placement, launch, leg, owner_nonce,
                  boot_id, cgroup_inode, host_cgroup, root_pid,
                  root_start_ticks, cgroup, provider, signature)
             VALUES (?1, ?2, 'standalone', 'in_place_exec', 'in_place',
                     ?3, ?4, NULL, NULL, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT (agent) DO UPDATE SET
                 generation = excluded.generation,
                 placement = excluded.placement,
                 launch = excluded.launch,
                 leg = excluded.leg,
                 owner_nonce = excluded.owner_nonce,
                 boot_id = excluded.boot_id,
                 root_pid = excluded.root_pid,
                 root_start_ticks = excluded.root_start_ticks,
                 cgroup = excluded.cgroup,
                 provider = excluded.provider,
                 signature = excluded.signature",
            params![
                agent.0,
                generation,
                owner_nonce,
                boot_id,
                i64::from(root_pid),
                root_start_ticks as i64,
                cgroup,
                provider,
                signature,
            ],
        )?;
        Ok(())
    }

    /// Every persisted InPlace ownership row (daemon tracking scans).
    pub fn in_place_ownerships(&self) -> Result<Vec<OwnershipFields>> {
        let mut statement = self.0.prepare(
            "SELECT agent, generation, placement, launch, leg, owner_nonce,
                    boot_id, cgroup_inode, host_cgroup, root_pid,
                    root_start_ticks, cgroup, provider, signature
             FROM agent_ownership o WHERE leg = 'in_place'
               AND NOT EXISTS (SELECT 1 FROM reservations r
                               WHERE r.id = 'exec-' || o.agent
                                 AND r.state IN ('released', 'failed', 'expired', 'rejected'))
             ORDER BY agent",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(OwnershipFields {
                agent: AgentId(row.get(0)?),
                generation: row.get(1)?,
                placement: row.get(2)?,
                launch: row.get(3)?,
                leg: row.get(4)?,
                owner_nonce: row.get(5)?,
                boot_id: row.get(6)?,
                cgroup_inode: row.get(7)?,
                host_cgroup: row.get(8)?,
                root_pid: row.get(9)?,
                root_start_ticks: row.get(10)?,
                cgroup: row.get(11)?,
                provider: row.get(12)?,
                signature: row.get(13)?,
            })
        })?;
        let mut fields = Vec::new();
        for row in rows {
            fields.push(row?);
        }
        Ok(fields)
    }

    /// InPlace ownership row for a workload identity (B3 dedup):
    /// (root_pid, root_start_ticks, boot_id) must all match.
    pub fn in_place_by_identity(
        &self,
        root_pid: u32,
        root_start_ticks: u64,
        boot_id: &str,
    ) -> Result<Option<OwnershipFields>> {
        let row = self
            .0
            .query_row(
                "SELECT agent, generation, placement, launch, leg, owner_nonce,
                        boot_id, cgroup_inode, host_cgroup, root_pid,
                        root_start_ticks, cgroup, provider, signature
                 FROM agent_ownership
                 WHERE leg = 'in_place' AND root_pid = ?1
                   AND root_start_ticks = ?2 AND boot_id = ?3
                 ORDER BY generation DESC LIMIT 1",
                params![i64::from(root_pid), root_start_ticks as i64, boot_id],
                |row| {
                    Ok(OwnershipFields {
                        agent: AgentId(row.get(0)?),
                        generation: row.get(1)?,
                        placement: row.get(2)?,
                        launch: row.get(3)?,
                        leg: row.get(4)?,
                        owner_nonce: row.get(5)?,
                        boot_id: row.get(6)?,
                        cgroup_inode: row.get(7)?,
                        host_cgroup: row.get(8)?,
                        root_pid: row.get(9)?,
                        root_start_ticks: row.get(10)?,
                        cgroup: row.get(11)?,
                        provider: row.get(12)?,
                        signature: row.get(13)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// Record the actual scope cgroup path + inode once daemon tracking
    /// observes the workload inside it (InPlace leg completion).
    pub fn fill_in_place_cgroup(
        &self,
        agent: &AgentId,
        cgroup: &str,
        cgroup_inode: u64,
    ) -> Result<()> {
        self.0.execute(
            "UPDATE agent_ownership
             SET cgroup = ?2, cgroup_inode = ?3
             WHERE agent = ?1 AND leg = 'in_place'",
            params![agent.0, cgroup, cgroup_inode as i64],
        )?;
        Ok(())
    }

    /// Persist the DaemonSpawn (Supervised leg) ownership row before
    /// GO: root identity is the supervisor process (ARCH §3).
    #[allow(clippy::too_many_arguments)]
    pub fn record_supervised_ownership(
        &self,
        agent: &AgentId,
        generation: i64,
        owner_nonce: &str,
        boot_id: &str,
        supervisor_pid: u32,
        supervisor_start_ticks: u64,
        cgroup: &str,
        cgroup_inode: Option<u64>,
        provider: &str,
        signature: &str,
    ) -> Result<()> {
        self.0.execute(
            "INSERT INTO agent_ownership
                 (agent, generation, placement, launch, leg, owner_nonce,
                  boot_id, cgroup_inode, host_cgroup, root_pid,
                  root_start_ticks, cgroup, provider, signature)
             VALUES (?1, ?2, 'standalone', 'daemon_spawn', 'supervised',
                     ?3, ?4, ?8, NULL, ?5, ?6, ?7, ?9, ?10)
             ON CONFLICT (agent) DO UPDATE SET
                 generation = excluded.generation,
                 placement = excluded.placement,
                 launch = excluded.launch,
                 leg = excluded.leg,
                 owner_nonce = excluded.owner_nonce,
                 boot_id = excluded.boot_id,
                 cgroup_inode = excluded.cgroup_inode,
                 root_pid = excluded.root_pid,
                 root_start_ticks = excluded.root_start_ticks,
                 cgroup = excluded.cgroup,
                 provider = excluded.provider,
                 signature = excluded.signature",
            params![
                agent.0,
                generation,
                owner_nonce,
                boot_id,
                i64::from(supervisor_pid),
                supervisor_start_ticks as i64,
                cgroup,
                cgroup_inode.map(|inode| inode as i64),
                provider,
                signature,
            ],
        )?;
        Ok(())
    }

    /// Every persisted Supervised ownership row (DaemonSpawn recovery).
    pub fn supervised_ownerships(&self) -> Result<Vec<OwnershipFields>> {
        let mut statement = self.0.prepare(
            "SELECT agent, generation, placement, launch, leg, owner_nonce,
                    boot_id, cgroup_inode, host_cgroup, root_pid,
                    root_start_ticks, cgroup, provider, signature
             FROM agent_ownership o WHERE leg = 'supervised'
               AND NOT EXISTS (SELECT 1 FROM reservations r
                               WHERE r.id = 'spawn-' || o.agent
                                 AND r.state IN ('released', 'failed', 'expired', 'rejected'))
             ORDER BY agent",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(OwnershipFields {
                agent: AgentId(row.get(0)?),
                generation: row.get(1)?,
                placement: row.get(2)?,
                launch: row.get(3)?,
                leg: row.get(4)?,
                owner_nonce: row.get(5)?,
                boot_id: row.get(6)?,
                cgroup_inode: row.get(7)?,
                host_cgroup: row.get(8)?,
                root_pid: row.get(9)?,
                root_start_ticks: row.get(10)?,
                cgroup: row.get(11)?,
                provider: row.get(12)?,
                signature: row.get(13)?,
            })
        })?;
        let mut fields = Vec::new();
        for row in rows {
            fields.push(row?);
        }
        Ok(fields)
    }

    /// Record a DaemonSpawn workload's delivered exit (migration 11):
    /// exactly the supervisor status file's outcome, once.
    pub fn record_spawn_exit(
        &self,
        worker_id: &str,
        exit_code: Option<i32>,
        signal: Option<i32>,
        raw_status: i32,
    ) -> Result<()> {
        self.0.execute(
            "INSERT INTO spawn_exits (worker_id, exit_code, signal, raw_status)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (worker_id) DO NOTHING",
            params![worker_id, exit_code, signal, raw_status],
        )?;
        Ok(())
    }

    /// The recorded exit for a DaemonSpawn worker, if delivered.
    pub fn spawn_exit(&self, worker_id: &str) -> Result<Option<SpawnExit>> {
        let row = self
            .0
            .query_row(
                "SELECT exit_code, signal, raw_status FROM spawn_exits WHERE worker_id = ?1",
                [worker_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        Ok(row)
    }

    /// Fill boot id / cgroup inode for a persisted ownership row when the
    /// launcher knows them. Unknown values leave the stored ones alone.
    pub fn fill_ownership_identity(
        &self,
        id: &AgentId,
        boot_id: Option<&str>,
        cgroup_inode: Option<u64>,
    ) -> Result<()> {
        self.0.execute(
            "UPDATE agent_ownership
             SET boot_id = COALESCE(?2, boot_id),
                 cgroup_inode = COALESCE(?3, cgroup_inode)
             WHERE agent = ?1",
            params![id.0, boot_id, cgroup_inode.map(|n| n as i64)],
        )?;
        Ok(())
    }
}
